//! The registry task, ownership and the `repo` and `workspace` operations,
//! driven through a real `eawfd` in a temporary home. Each hub here runs
//! with the user's global and system git configuration switched off, so
//! the commits it makes do not depend on the machine.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use eawf_hub::ops::repo::{HandoverProbe, handover};
use eawf_hub::ownership::{self, Owner};
use eawf_hub::registry::{Identity, REGISTRY_FILE, Refusal, RegistryTask};
use eawf_layout::{Class, Instance, Repo, SOCKET_PATH_LIMIT};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::format::{FORMAT_READ_MIN, FORMAT_WRITE};
use eawf_model::keys::ProjectCode;
use eawf_model::repo_ops::RepoHandoverParams;
use eawf_store::registry::{Registry, RepoEntry, RepoId, Workspace, repo_id};
use eawf_testkit::Client;
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// How long a hub may take to answer ping ready.
const READY_WAIT: Duration = Duration::from_secs(10);

/// The registration time every fixture registry records.
const REGISTERED_AT: &str = "2026-01-01T00:00:00Z";

// ------------------------------------------------------------- fixtures

/// A temporary folder holding hub homes and repositories, short enough
/// that eawf-layout keeps the socket of a hub home below it in that home.
/// The socket is measured on the canonical path, as on macOS that of the
/// temporary folder gains `/private`, for a home of the longest instance
/// name, 16 characters.
fn scratch() -> Result<TempDir, Box<dyn Error>> {
    let dir = tempfile::Builder::new().prefix("eawf-reg-").tempdir()?;
    let socket = fs::canonicalize(dir.path())?
        .join("x".repeat(16))
        .join("run")
        .join("hub.sock");
    if socket.as_os_str().len() < SOCKET_PATH_LIMIT {
        return Ok(dir);
    }
    Ok(tempfile::Builder::new()
        .prefix("eawf-reg-")
        .tempdir_in("/tmp")?)
}

/// Creates the hub home `<parent>/<instance>` with its `instance.json`.
fn hub_home(parent: &Path, instance: &str) -> Result<PathBuf, Box<dyn Error>> {
    let home = parent.join(instance);
    fs::create_dir_all(&home)?;
    let record = json!({
        "instance": instance,
        "version": env!("CARGO_PKG_VERSION"),
        "bin_dir": Path::new(env!("CARGO_BIN_EXE_eawfd")).parent(),
        "store_format": { "read_min": FORMAT_READ_MIN, "write": FORMAT_WRITE },
        "protocol": 1,
        "installed_at": REGISTERED_AT,
    });
    fs::write(home.join("instance.json"), record.to_string())?;
    Ok(home)
}

/// Runs git in `dir` with the user's configuration switched off and
/// returns its standard output.
fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// Creates an empty git repository at `<parent>/<name>` with a fixture
/// identity; when `code` is given it is a managed tree of that project.
fn fixture(parent: &Path, name: &str, code: Option<&str>) -> Result<PathBuf, Box<dyn Error>> {
    let dir = parent.join(name);
    fs::create_dir_all(&dir)?;
    git(&dir, &["init", "--quiet", "--initial-branch=main"])?;
    git(&dir, &["config", "user.name", "eawf fixture"])?;
    git(&dir, &["config", "user.email", ""])?;
    if let Some(code) = code {
        let repo = repo_at(&dir);
        if let Some(folder) = repo.decisions().parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(repo.decisions(), "")?;
        fs::write(
            repo.config(),
            format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{code}\"\n"),
        )?;
    }
    Ok(fs::canonicalize(dir)?)
}

/// The managed repository whose main checkout is `dir`.
fn repo_at(dir: &Path) -> Repo {
    Repo {
        main_root: dir.to_path_buf(),
        class: Class::Managed,
    }
}

/// The registry entry of the repository at `dir`, in `workspace`.
fn entry(dir: &Path, code: &str, workspace: Option<&str>) -> Result<RepoEntry, Box<dyn Error>> {
    let common_dir = dir.join(".git");
    let id = if common_dir.exists() {
        repo_id(&common_dir)?
    } else {
        "0123456789abcdef".parse::<RepoId>()?
    };
    Ok(RepoEntry {
        code: code.parse()?,
        repo_id: id,
        main_root: dir.to_path_buf(),
        common_dir: Some(common_dir),
        workspace: workspace.map(str::parse).transpose()?,
        registered_at: REGISTERED_AT.parse()?,
    })
}

/// The workspace `key` with `members`.
fn workspace(key: &str, members: &[&str]) -> Result<Workspace, Box<dyn Error>> {
    Ok(Workspace {
        key: key.parse()?,
        title: None,
        charter: None,
        members: members
            .iter()
            .map(|code| code.parse::<ProjectCode>())
            .collect::<Result<_, _>>()?,
    })
}

/// Reads the registry of the hub home `home`.
fn registry(home: &Path) -> Result<Registry, Box<dyn Error>> {
    Ok(Registry::read(&home.join(REGISTRY_FILE))?)
}

/// Returns the instance `owner.json` of the repository at `dir` names.
fn owner(dir: &Path) -> Result<Option<String>, Box<dyn Error>> {
    Ok(match ownership::read(&repo_at(dir))? {
        Owner::Claimed(record) => Some(record.instance),
        Owner::Unclaimed => None,
        Owner::Unreadable(error) => return Err(error.into()),
    })
}

// ------------------------------------------------------------------ hub

/// A running `eawfd` serving the hub home it was started in; dropping it
/// kills the process.
struct TestHub {
    child: Child,
    socket: PathBuf,
}

impl TestHub {
    /// Starts `eawfd hub run --foreground` with `EAWF_HOME` at `home` and
    /// its working directory at `cwd`, and waits until ping answers ready.
    fn start(home: &Path, cwd: &Path) -> Result<Self, Box<dyn Error>> {
        let mut eawfd = Command::new(env!("CARGO_BIN_EXE_eawfd"));
        let child = eawf_testkit::without_logins(&mut eawfd, &home.join("operator"))
            .args(["hub", "run", "--foreground"])
            .current_dir(cwd)
            .env("EAWF_HOME", home)
            .env_remove("EAWF_INSTANCE")
            .env_remove("EAWF_ROOT")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut hub = Self {
            child,
            socket: home.join("run").join("hub.sock"),
        };
        let deadline = Instant::now() + READY_WAIT;
        while Instant::now() < deadline {
            if let Some(status) = hub.child.try_wait()? {
                return Err(format!("eawfd exited with {status}").into());
            }
            if let Ok(mut client) = Client::connect(&hub.socket)
                && let Ok(answer) = client.call("daemon.ping", &json!({}))
                && answer["result"]["state"] == "ready"
            {
                return Ok(hub);
            }
            thread::sleep(Duration::from_millis(5));
        }
        hub.stop();
        Err("eawfd did not answer ready".into())
    }

    /// Sends one request and returns its `result`.
    fn call(&self, method: &str, params: &Value) -> Result<Value, Box<dyn Error>> {
        let answer = Client::connect(&self.socket)?.call(method, params)?;
        match answer.get("result") {
            Some(result) => Ok(result.clone()),
            None => Err(format!("{method} answered {answer}").into()),
        }
    }

    fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for TestHub {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Returns the first refusal of a refused answer as its code, message and
/// remediation.
fn refusal(result: &Value) -> Result<(ErrorCode, String, String), Box<dyn Error>> {
    if result["status"] != "refused" {
        return Err(format!("not refused: {result}").into());
    }
    let error = &result["errors"][0];
    Ok((
        serde_json::from_value(error["code"].clone())?,
        error["message"].as_str().unwrap_or_default().to_owned(),
        error["remediation"].as_str().unwrap_or_default().to_owned(),
    ))
}

fn add(hub: &TestHub, path: &Path) -> Result<Value, Box<dyn Error>> {
    hub.call(
        "repo.add",
        &json!({ "idempotency_key": "add", "path": path }),
    )
}

// ------------------------------------------------------- the criteria

#[test]
fn registry_keeps_workspaces_through_add_move_remove_and_prune() -> TestResult {
    let scratch = scratch()?;
    let root = scratch.path();
    let home = hub_home(root, "test-ws")?;
    let a1 = fixture(root, "a1", Some("AONE"))?;
    let a2 = fixture(root, "a2", Some("ATWO"))?;
    let b1 = fixture(root, "b1", Some("BONE"))?;
    let a1_clone = fixture(root, "a1-clone", Some("AONE"))?;
    let extra = fixture(root, "extra", Some("EXTRA"))?;
    let gone = root.join("gone");
    let workspaces: BTreeMap<String, Workspace> = [
        ("WA".to_owned(), workspace("WA", &["AONE", "ATWO"])?),
        ("WB".to_owned(), workspace("WB", &["BONE"])?),
    ]
    .into();
    let repos: BTreeMap<String, RepoEntry> = [
        ("AONE".to_owned(), entry(&a1, "AONE", Some("WA"))?),
        ("ATWO".to_owned(), entry(&a2, "ATWO", Some("WA"))?),
        ("BONE".to_owned(), entry(&b1, "BONE", Some("WB"))?),
        ("GONE".to_owned(), entry(&gone, "GONE", None)?),
    ]
    .into();
    Registry {
        repos,
        workspaces: workspaces.clone(),
        ..Registry::default()
    }
    .write(&home.join(REGISTRY_FILE))?;
    let hub = TestHub::start(&home, root)?;

    let added = add(&hub, &extra)?;
    assert_eq!(added["code"], "EXTRA", "{added}");
    assert_eq!(registry(&home)?.workspaces, workspaces, "after repo.add");

    let moved = hub.call(
        "repo.move",
        &json!({ "idempotency_key": "move", "code": "AONE", "path": a1_clone }),
    )?;
    assert_eq!(moved["main_root"], json!(a1_clone), "{moved}");
    assert_eq!(registry(&home)?.workspaces, workspaces, "after repo.move");

    let removed = hub.call(
        "repo.remove",
        &json!({ "idempotency_key": "remove", "code": "EXTRA" }),
    )?;
    assert_eq!(removed["removed"], true, "{removed}");
    assert_eq!(registry(&home)?.workspaces, workspaces, "after repo.remove");

    let pruned = hub.call(
        "repo.prune",
        &json!({ "idempotency_key": "prune", "yes": true }),
    )?;
    assert_eq!(pruned["removed"], json!(["GONE"]), "{pruned}");
    let after = registry(&home)?;
    assert_eq!(after.workspaces, workspaces, "after repo.prune");
    assert_eq!(
        after.repos.keys().map(String::as_str).collect::<Vec<_>>(),
        ["AONE", "ATWO", "BONE"]
    );
    Ok(())
}

#[test]
fn ownership_recovery_binds_with_an_unparsable_registry_and_never_rewrites_it() -> TestResult {
    let scratch = scratch()?;
    let root = scratch.path();
    let home = hub_home(root, "test-broken")?;
    let broken = b"{\"format\": 2, \"repos\": {\"ABC\": ".to_vec();
    fs::write(home.join(REGISTRY_FILE), &broken)?;
    let repo = fixture(root, "abc", Some("ABC"))?;
    let hub = TestHub::start(&home, root)?;

    let (code, message, remediation) = refusal(&add(&hub, &repo)?)?;
    assert_eq!(code, ErrorCode::RepoNotRegistered);
    assert_eq!(code.exit(), Some(ExitCode::UserError));
    assert!(
        message.contains("registry.json does not parse"),
        "{message}"
    );
    assert!(message.contains(" at 1:"), "{message}");
    assert!(remediation.contains("eawf repo add"), "{remediation}");
    assert_eq!(fs::read(home.join(REGISTRY_FILE))?, broken);
    assert_eq!(owner(&repo)?, None, "a refusal claims nothing");

    // Every registry read refuses the same way; the repo.list route
    // answers through it.
    let task = RegistryTask::load(Identity::running(Instance::parse("test-broken")?, home));
    match task.list() {
        Err(Refusal::Domain(error)) => {
            assert_eq!(error.code, ErrorCode::RepoNotRegistered);
            assert!(error.message.contains(" at 1:"), "{}", error.message);
        }
        other => return Err(format!("list answered {other:?}").into()),
    }
    Ok(())
}

#[test]
fn ownership_recovery_claims_a_deleted_owner_file_again() -> TestResult {
    let scratch = scratch()?;
    let root = scratch.path();
    let home = hub_home(root, "test-reclaim")?;
    let repo = fixture(root, "abc", Some("ABC"))?;
    let hub = TestHub::start(&home, root)?;

    add(&hub, &repo)?;
    assert_eq!(owner(&repo)?.as_deref(), Some("test-reclaim"));
    let owner_file = repo_at(&repo).runtime_file(eawf_layout::RuntimeFile::Owner)?;
    fs::remove_file(&owner_file)?;

    let again = add(&hub, &repo)?;
    assert_eq!(again["code"], "ABC", "{again}");
    assert_eq!(owner(&repo)?.as_deref(), Some("test-reclaim"));
    Ok(())
}

/// Stops a hand-over once the registry is written, as a crash there would.
struct StopAfterRegistryWrite;

impl HandoverProbe for StopAfterRegistryWrite {
    fn registry_written(&mut self) -> ControlFlow<()> {
        ControlFlow::Break(())
    }
}

#[test]
fn ownership_recovery_completes_a_handover_stopped_after_its_registry_write() -> TestResult {
    let scratch = scratch()?;
    let root = scratch.path();
    let source = hub_home(root, "test-src")?;
    let target = hub_home(root, "test-dst")?;
    fs::write(
        root.join("instances.json"),
        json!([
            { "name": "test-src", "hub_home": source },
            { "name": "test-dst", "hub_home": target },
        ])
        .to_string(),
    )?;
    let repo = fixture(root, "abc", Some("ABC"))?;
    let request = RepoHandoverParams {
        idempotency_key: "handover".to_owned(),
        code: "ABC".parse()?,
        to_instance: "test-dst".to_owned(),
        force_orphan: false,
    };

    {
        let hub = TestHub::start(&source, root)?;
        add(&hub, &repo)?;
    }
    let task = RegistryTask::load(Identity::running(
        Instance::parse("test-src")?,
        source.clone(),
    ));
    let stopped = handover(&task, &request, &mut StopAfterRegistryWrite)
        .map_err(|refusal| format!("{refusal:?}"))?;
    assert!(!stopped.done);
    assert!(registry(&source)?.repos.is_empty());
    assert_eq!(owner(&repo)?.as_deref(), Some("test-src"));

    let hub = TestHub::start(&source, root)?;
    let registered = add(&hub, &repo)?;
    assert_eq!(registered["code"], "ABC", "{registered}");
    let done = hub.call(
        "repo.handover",
        &json!({ "idempotency_key": "rerun", "code": "ABC", "to_instance": "test-dst" }),
    )?;
    assert_eq!(done["done"], true, "{done}");
    assert_eq!(owner(&repo)?.as_deref(), Some("test-dst"));
    assert!(registry(&source)?.repos.is_empty());
    Ok(())
}

#[test]
fn repo_ops_init_commits_exactly_the_two_committed_files() -> TestResult {
    let scratch = scratch()?;
    let root = scratch.path();
    let home = hub_home(root, "test-init")?;
    let repo = fixture(root, "fresh", None)?;
    fs::write(repo.join("notes.txt"), "staged before init\n")?;
    git(&repo, &["add", "notes.txt"])?;
    let hub = TestHub::start(&home, root)?;

    let answer = hub.call(
        "repo.init",
        &json!({ "idempotency_key": "init", "cwd": repo, "code": "ABC", "commit": true }),
    )?;
    assert_eq!(answer["entry"]["code"], "ABC", "{answer}");
    assert_eq!(answer["classified"], "NotManaged");
    let paths = |dir: &Path| -> Vec<String> {
        let layout = repo_at(dir);
        [layout.config(), layout.decisions()]
            .iter()
            .filter_map(|path| path.strip_prefix(dir).ok())
            .map(|path| path.to_string_lossy().into_owned())
            .collect()
    };
    let committed: Vec<String> = git(&repo, &["show", "--name-only", "--format=", "HEAD"])?
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(committed, paths(&repo));
    assert_eq!(
        git(&repo, &["diff", "--cached", "--name-only"])?.trim(),
        "notes.txt",
        "a change staged before init stays staged and uncommitted"
    );
    assert_eq!(git(&repo, &["rev-list", "--count", "HEAD"])?.trim(), "1");
    assert_eq!(answer["commit"], git(&repo, &["rev-parse", "HEAD"])?.trim());
    assert_eq!(owner(&repo)?.as_deref(), Some("test-init"));
    assert!(registry(&home)?.repos.contains_key("ABC"));
    Ok(())
}

#[test]
fn repo_ops_add_of_a_second_clone_answers_project_code_taken() -> TestResult {
    let scratch = scratch()?;
    let root = scratch.path();
    let home = hub_home(root, "test-taken")?;
    let first = fixture(root, "first", Some("ABC"))?;
    let second = fixture(root, "second", Some("ABC"))?;
    let hub = TestHub::start(&home, root)?;

    add(&hub, &first)?;
    let (code, message, _) = refusal(&add(&hub, &second)?)?;
    assert_eq!(code, ErrorCode::ProjectCodeTaken);
    assert_eq!(code.exit(), Some(ExitCode::StateConflict));
    assert!(message.contains(&first.display().to_string()), "{message}");
    assert_eq!(owner(&second)?, None);
    Ok(())
}

#[test]
fn repo_ops_add_of_a_repository_another_instance_owns_answers_repo_owned_by_instance() -> TestResult
{
    let scratch = scratch()?;
    let root = scratch.path();
    let first_home = hub_home(root, "test-first")?;
    let other_home = hub_home(root, "test-other")?;
    let repo = fixture(root, "abc", Some("ABC"))?;
    let first = TestHub::start(&first_home, root)?;
    let other = TestHub::start(&other_home, root)?;

    add(&first, &repo)?;
    let (code, message, remediation) = refusal(&add(&other, &repo)?)?;
    assert_eq!(code, ErrorCode::RepoOwnedByInstance);
    assert_eq!(code.exit(), Some(ExitCode::StateConflict));
    assert!(
        message.contains("owned by instance test-first"),
        "{message}"
    );
    assert!(
        remediation.contains("eawf repo handover ABC --to test-other"),
        "{remediation}"
    );
    assert!(registry(&other_home)?.repos.is_empty());
    assert_eq!(owner(&repo)?.as_deref(), Some("test-first"));
    Ok(())
}

#[test]
fn hub_serves_registry_not_cwd() -> TestResult {
    let scratch = scratch()?;
    let root = scratch.path();
    let home = hub_home(root, "test-cwd")?;
    // A decoy managed tree in the hub's own working directory.
    let decoy = repo_at(&home);
    if let Some(folder) = decoy.decisions().parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(
        decoy.config(),
        "schema_version = \"2.0\"\n\n[project]\ncode = \"DECOY\"\n",
    )?;
    let repo = fixture(root, "abc", Some("ABC"))?;
    Registry {
        repos: [("ABC".to_owned(), entry(&repo, "ABC", None)?)].into(),
        ..Registry::default()
    }
    .write(&home.join(REGISTRY_FILE))?;
    let registry_bytes = fs::read(home.join(REGISTRY_FILE))?;
    let hub = TestHub::start(&home, &home)?;

    let (code, _, _) = refusal(&hub.call(
        "repo.add",
        &json!({ "idempotency_key": "relative", "path": "." }),
    )?)?;
    assert_eq!(code, ErrorCode::SchemaValidationFailed);

    let served = add(&hub, &repo)?;
    assert_eq!(served["code"], "ABC", "{served}");
    assert_eq!(served["main_root"], json!(repo));
    assert_eq!(served["state"], "idle");
    let pruned = hub.call(
        "repo.prune",
        &json!({ "idempotency_key": "prune", "yes": false }),
    )?;
    assert_eq!(pruned["missing"], json!([]), "{pruned}");

    assert_eq!(owner(&repo)?.as_deref(), Some("test-cwd"));
    assert_eq!(owner(&home)?, None, "nothing claimed in the hub's cwd");
    assert!(!home.join(Repo::RUNTIME_DIR_REL).exists());
    assert_eq!(fs::read(home.join(REGISTRY_FILE))?, registry_bytes);

    let task = RegistryTask::load(Identity::running(Instance::parse("test-cwd")?, home));
    let listed = task.list().map_err(|refusal| format!("{refusal:?}"))?;
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].main_root, repo);
    Ok(())
}

#[test]
fn repo_ops_init_refuses_outside_git_and_in_a_linked_worktree() -> TestResult {
    let scratch = scratch()?;
    let root = scratch.path();
    let home = hub_home(root, "test-refuse")?;
    let plain = root.join("plain");
    fs::create_dir_all(&plain)?;
    let repo = fixture(root, "main", None)?;
    git(&repo, &["commit", "--quiet", "--allow-empty", "-m", "root"])?;
    let linked = root.join("linked");
    git(
        &repo,
        &["worktree", "add", "--quiet", &linked.to_string_lossy()],
    )?;
    let hub = TestHub::start(&home, root)?;
    let init = |cwd: &Path| {
        hub.call(
            "repo.init",
            &json!({ "idempotency_key": "init", "cwd": cwd, "code": "ABC" }),
        )
    };

    let (code, message, _) = refusal(&init(&plain)?)?;
    assert_eq!(code, ErrorCode::RepoNotRegistered);
    assert!(message.starts_with("not a git repository"), "{message}");
    let (code, message, remediation) = refusal(&init(&linked)?)?;
    assert_eq!(code, ErrorCode::RepoNotRegistered);
    assert!(message.contains("linked worktree"), "{message}");
    assert_eq!(remediation, "run eawf init there");
    let (code, _, _) = refusal(&init(Path::new("relative"))?)?;
    assert_eq!(code, ErrorCode::SchemaValidationFailed);
    assert!(
        !repo_at(&repo).config().exists(),
        "a refusal writes nothing"
    );
    assert!(registry(&home)?.repos.is_empty());
    Ok(())
}

#[test]
fn repo_ops_add_refuses_a_tree_that_is_not_managed_or_does_not_exist() -> TestResult {
    let scratch = scratch()?;
    let root = scratch.path();
    let home = hub_home(root, "test-unmanaged")?;
    let bare_tree = fixture(root, "unmanaged", None)?;
    let hub = TestHub::start(&home, root)?;

    let (code, message, remediation) = refusal(&add(&hub, &bare_tree)?)?;
    assert_eq!(code, ErrorCode::RepoNotRegistered);
    assert!(message.starts_with("not an eawf repository"), "{message}");
    assert_eq!(remediation, "run eawf init");
    let (code, message, _) = refusal(&add(&hub, &root.join("nowhere"))?)?;
    assert_eq!(code, ErrorCode::RepoNotRegistered);
    assert!(message.starts_with("no such directory"), "{message}");
    assert!(!bare_tree.join(Repo::RUNTIME_DIR_REL).exists());
    Ok(())
}

#[test]
fn repo_ops_handover_refuses_a_target_not_installed_or_of_another_format() -> TestResult {
    let scratch = scratch()?;
    let root = scratch.path();
    let source = hub_home(root, "test-from")?;
    let old = hub_home(root, "test-old")?;
    let mut record: Value = serde_json::from_slice(&fs::read(old.join("instance.json"))?)?;
    record["store_format"] = json!({ "read_min": 1, "write": FORMAT_WRITE - 1 });
    fs::write(old.join("instance.json"), record.to_string())?;
    fs::write(
        root.join("instances.json"),
        json!([{ "name": "test-old", "hub_home": old }]).to_string(),
    )?;
    let repo = fixture(root, "abc", Some("ABC"))?;
    let hub = TestHub::start(&source, root)?;
    add(&hub, &repo)?;
    let hand = |to: &str| {
        hub.call(
            "repo.handover",
            &json!({ "idempotency_key": to, "code": "ABC", "to_instance": to }),
        )
    };

    let (code, message, _) = refusal(&hand("test-none")?)?;
    assert_eq!(code, ErrorCode::OwnerInstanceMissing);
    assert_eq!(code.exit(), Some(ExitCode::DaemonUnreachable));
    assert!(message.contains("test-none is not installed"), "{message}");
    let (code, _, _) = refusal(&hand("test-old")?)?;
    assert_eq!(code, ErrorCode::HandoverFormatUnsupported);
    assert_eq!(code.exit(), Some(ExitCode::NeedsOperator));
    let same = hand("test-from")?;
    assert_eq!(same["done"], true, "{same}");
    assert_eq!(owner(&repo)?.as_deref(), Some("test-from"));
    assert!(registry(&source)?.repos.contains_key("ABC"));
    let (code, _, _) = refusal(&hub.call(
        "repo.handover",
        &json!({ "idempotency_key": "x", "code": "NOPE", "to_instance": "test-old" }),
    )?)?;
    assert_eq!(code, ErrorCode::RepoNotRegistered);
    Ok(())
}

#[test]
fn workspace_ops_keep_both_sides_of_membership_and_refuse_by_code() -> TestResult {
    let scratch = scratch()?;
    let root = scratch.path();
    let home = hub_home(root, "test-groups")?;
    let hub = TestHub::start(&home, root)?;
    for code in ["AAA", "BBB", "CCC"] {
        let dir = fixture(root, &code.to_lowercase(), Some(code))?;
        add(&hub, &dir)?;
    }
    let create = |key: &str, members: &[&str]| {
        hub.call(
            "workspace.add",
            &json!({ "idempotency_key": key, "record": { "key": key, "members": members } }),
        )
    };
    let member = |key: &str, add: &[&str], remove: &[&str]| {
        hub.call(
            "workspace.member",
            &json!({ "idempotency_key": key, "key": key, "add": add, "remove": remove }),
        )
    };

    let created = create("GRP", &["BBB", "AAA"])?;
    assert_eq!(
        created["workspace"]["members"],
        json!(["AAA", "BBB"]),
        "{created}"
    );
    assert_eq!(created["envelope"]["status"], "ok");
    let reg = registry(&home)?;
    assert_eq!(
        reg.repos["AAA"].workspace.as_ref().map(ProjectCode::as_str),
        Some("GRP")
    );

    let refused = |result: Value| refusal(&result).map(|(code, _, _)| code);
    assert_eq!(
        refused(create("GRP", &["CCC"])?)?,
        ErrorCode::WorkspaceAlreadyRegistered
    );
    assert_eq!(
        refused(create("bad key", &["CCC"])?)?,
        ErrorCode::SchemaValidationFailed
    );
    assert_eq!(
        refused(create("OTHER", &[])?)?,
        ErrorCode::SchemaValidationFailed
    );
    assert_eq!(
        refused(create("OTHER", &["ZZZ"])?)?,
        ErrorCode::RepoNotRegistered
    );
    assert_eq!(
        refused(create("OTHER", &["AAA"])?)?,
        ErrorCode::CrossWorkspaceMutationForbidden
    );
    assert_eq!(
        refused(member("NONE", &["CCC"], &[])?)?,
        ErrorCode::WorkspaceNotRegistered
    );
    assert_eq!(
        refused(member("GRP", &[], &["CCC"])?)?,
        ErrorCode::ProjectNotMember
    );

    let changed = member("GRP", &["CCC"], &["AAA", "BBB"])?;
    assert_eq!(changed["workspace"]["members"], json!(["CCC"]), "{changed}");
    let reg = registry(&home)?;
    assert_eq!(reg.repos["AAA"].workspace, None);
    assert_eq!(
        reg.repos["CCC"].workspace.as_ref().map(ProjectCode::as_str),
        Some("GRP")
    );

    let emptied = member("GRP", &[], &["CCC"])?;
    assert_eq!(emptied["workspace"]["members"], json!([]), "{emptied}");
    let reg = registry(&home)?;
    assert!(
        reg.workspaces.is_empty(),
        "the last member leaving deletes the record"
    );
    assert_eq!(reg.repos["CCC"].workspace, None);
    Ok(())
}
