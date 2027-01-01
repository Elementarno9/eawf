//! `eawf init` and the `repo` and `workspace` verbs against a real
//! `eawfd`: the hub homes of two test instances, `t1` and `t2`, sit side by
//! side with the `instances.json` that lists them, and each hub and git
//! call runs with the user's global and system git configuration switched
//! off, so the commits made do not depend on the machine.

#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::{GITIGNORE_BLOCK, Repo, SOCKET_PATH_LIMIT};
use eawf_model::format::{FORMAT_READ_MIN, FORMAT_WRITE};
use eawf_model::keys::{ProjectCode, RunKey};
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_testkit::Client;
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// How long a hub may take to answer ping ready.
const READY_WAIT: Duration = Duration::from_secs(10);

/// The install time every test home records.
const INSTALLED_AT: &str = "2026-01-01T00:00:00Z";

/// The file the hub keeps its registry in, in its home.
const REGISTRY_FILE: &str = "registry.json";

// ------------------------------------------------------------- fixtures

/// A temporary folder holding the hub homes `t1` and `t2`, their
/// `instances.json` and the repositories, short enough that eawf-layout
/// keeps each hub's socket in its home.
struct Scratch {
    dir: TempDir,
}

impl Scratch {
    fn new() -> TestResult<Self> {
        let mut dir = tempfile::Builder::new().prefix("eawf-rv-").tempdir()?;
        // Measured on the canonical path the homes are given: on macOS
        // that of the temporary folder gains `/private`.
        let socket = fs::canonicalize(dir.path())?.join("t1/run/hub.sock");
        if socket.as_os_str().len() >= SOCKET_PATH_LIMIT {
            dir = tempfile::Builder::new()
                .prefix("eawf-rv-")
                .tempdir_in("/tmp")?;
        }
        let root = fs::canonicalize(dir.path())?;
        let mut installed = Vec::new();
        for instance in ["t1", "t2"] {
            let home = root.join(instance);
            fs::create_dir_all(&home)?;
            let eawfd = eawf_testkit::binary::eawfd()?;
            let record = json!({
                "instance": instance,
                "version": env!("CARGO_PKG_VERSION"),
                "bin_dir": eawfd.parent(),
                "store_format": { "read_min": FORMAT_READ_MIN, "write": FORMAT_WRITE },
                "protocol": 1,
                "installed_at": INSTALLED_AT,
            });
            fs::write(home.join("instance.json"), record.to_string())?;
            installed.push(json!({ "name": instance, "hub_home": home }));
        }
        fs::write(
            root.join("instances.json"),
            Value::Array(installed).to_string(),
        )?;
        Ok(Self { dir })
    }

    /// The folder itself, without symbolic links.
    fn root(&self) -> PathBuf {
        fs::canonicalize(self.dir.path()).unwrap_or_else(|_| self.dir.path().to_path_buf())
    }

    /// The hub home of the test instance `instance`.
    fn home(&self, instance: &str) -> PathBuf {
        self.root().join(instance)
    }

    /// Creates a folder at `name`, outside git.
    fn folder(&self, name: &str) -> TestResult<PathBuf> {
        let dir = self.root().join(name);
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }
}

/// Runs git in `dir` with the user's configuration switched off and
/// returns its standard output.
fn git(dir: &Path, args: &[&str]) -> TestResult<String> {
    let output = eawf_layout::process::command("git")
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

/// Creates an empty git repository at `dir` with a fixture identity.
fn empty_repo(dir: &Path) -> TestResult<PathBuf> {
    fs::create_dir_all(dir)?;
    git(dir, &["init", "--quiet", "--initial-branch=main"])?;
    git(dir, &["config", "user.name", "eawf fixture"])?;
    git(dir, &["config", "user.email", ""])?;
    Ok(fs::canonicalize(dir)?)
}

/// Creates a managed repository of project `code` at `<scratch>/<name>`,
/// its committed files and the managed ignore block committed, so its
/// working tree is clean.
fn managed(scratch: &Scratch, name: &str, code: &str) -> TestResult<PathBuf> {
    let dir = empty_repo(&scratch.root().join(name))?;
    let repo = repo_at(&dir);
    if let Some(folder) = repo.decisions().parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(repo.decisions(), "")?;
    fs::write(
        repo.config(),
        format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{code}\"\n"),
    )?;
    fs::write(dir.join(".gitignore"), GITIGNORE_BLOCK)?;
    git(&dir, &["add", "--all"])?;
    git(&dir, &["commit", "--quiet", "-m", "chore: fixture"])?;
    Ok(dir)
}

/// The managed repository whose main checkout is `dir`.
fn repo_at(dir: &Path) -> Repo {
    Repo {
        main_root: dir.to_path_buf(),
        class: eawf_layout::Class::Managed,
    }
}

/// Returns the instance the `owner.json` of the repository at `dir`
/// names, or `None` when it has none.
fn owner(dir: &Path) -> TestResult<Option<String>> {
    let path = dir.join(Repo::RUNTIME_DIR_REL).join("owner.json");
    if !path.exists() {
        return Ok(None);
    }
    let record: Value = serde_json::from_slice(&fs::read(path)?)?;
    Ok(record["instance"].as_str().map(str::to_owned))
}

/// Returns the registry the hub home `home` holds, `null` when it has
/// none yet.
fn registry(home: &Path) -> TestResult<Value> {
    match fs::read(home.join(REGISTRY_FILE)) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(error) => Err(error.into()),
    }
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
    /// waits until ping answers ready.
    fn start(home: &Path) -> TestResult<Self> {
        let mut eawfd = eawf_layout::process::command(eawf_testkit::binary::eawfd()?);
        let child = eawf_testkit::without_logins(&mut eawfd, &home.join("operator"))
            .args(["hub", "run", "--foreground"])
            .current_dir(home)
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
    fn call(&self, method: &str, params: &Value) -> TestResult<Value> {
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

// ----------------------------------------------------------------- eawf

/// The outcome of one `eawf` run.
struct Run {
    output: Output,
}

impl Run {
    /// The exit status; `None` when a signal ended the process.
    fn code(&self) -> Option<i32> {
        self.output.status.code()
    }

    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.output.stdout).into_owned()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    /// The JSON document on stdout.
    fn json(&self) -> TestResult<Value> {
        serde_json::from_slice(&self.output.stdout).map_err(|error| {
            format!(
                "stdout is not one JSON document ({error}): {}{}",
                self.stdout(),
                self.stderr()
            )
            .into()
        })
    }

    /// The code of the first refusal of a `--json` refusal envelope.
    fn refusal(&self) -> TestResult<String> {
        let document = self.json()?;
        document["errors"][0]["code"]
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| format!("no refusal: {document}").into())
    }

    /// Describes the run for an assertion message.
    fn describe(&self) -> String {
        format!(
            "exit {:?}\nstdout: {}\nstderr: {}",
            self.code(),
            self.stdout(),
            self.stderr()
        )
    }
}

/// Runs `eawf` with `args` in `dir`, reaching the hub of the home `home`.
fn eawf(home: &Path, dir: &Path, args: &[&str]) -> TestResult<Run> {
    let output = eawf_layout::process::command(env!("CARGO_BIN_EXE_eawf"))
        .args(args)
        .current_dir(dir)
        .env("EAWF_HOME", home)
        .env_remove("EAWF_INSTANCE")
        .env_remove("EAWF_ROOT")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()?;
    Ok(Run { output })
}

/// Runs `eawf` and fails unless it exits with `expected`.
fn eawf_exits(home: &Path, dir: &Path, args: &[&str], expected: i32) -> TestResult<Run> {
    let run = eawf(home, dir, args)?;
    if run.code() != Some(expected) {
        return Err(format!(
            "eawf {} expected exit {expected}: {}",
            args.join(" "),
            run.describe()
        )
        .into());
    }
    Ok(run)
}

/// Returns the path as `eawf` takes it on its command line.
fn arg(path: &Path) -> TestResult<&str> {
    path.to_str()
        .ok_or_else(|| "a fixture path is not UTF-8".into())
}

/// The Run the child scope tests start and end.
const RUN: &str = "RUN-00000001";

/// Starts [`RUN`] in the repository at `dir` of project `code` through
/// `hub`; it is QUEUED, which is not terminal.
fn start_run(hub: &TestHub, dir: &Path, code: &str) -> TestResult {
    let project: ProjectCode = code.parse()?;
    let urn = Urn::new(UrnTarget::Entity {
        workspace: project.clone(),
        project: project.clone(),
        repository: project,
        key: EntityKey::Run(RUN.parse::<RunKey>()?),
    })?;
    let created = hub.call(
        "domain.run.create",
        &json!({
            "cwd": dir,
            "urn": urn.to_string(),
            "expected_revision": 0,
            "idempotency_key": "start-run",
            "actor": "operator:OP-0001",
            "spec": { "key": RUN },
        }),
    )?;
    assert_eq!(created["status"], "ok", "{created}");
    Ok(())
}

/// Ends [`RUN`] of the repository at `dir`: RUNNING, then COMPLETED, as
/// its session would move it.
fn end_run(hub: &TestHub, dir: &Path) -> TestResult {
    for (revision, to) in [(1, "RUNNING"), (2, "COMPLETED")] {
        let moved = hub.call(
            "domain.transition.apply",
            &json!({
                "cwd": dir,
                "entity": { "kind": "run", "key": RUN },
                "to": to,
                "expected_revision": revision,
                "idempotency_key": format!("run-{to}"),
            }),
        )?;
        assert_eq!(moved["status"], "ok", "{moved}");
    }
    Ok(())
}

// ------------------------------------------------------------ init verbs

#[test]
fn init_verbs_commit_exactly_the_two_committed_files_on_an_empty_repository() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let _hub = TestHub::start(&home)?;
    let repo = empty_repo(&scratch.root().join("abc"))?;

    let run = eawf_exits(&home, &repo, &["init", "--yes"], 0)?;
    assert!(
        run.stdout().contains("initialised ABC"),
        "{}",
        run.describe()
    );

    let tracked = git(&repo, &["ls-files", Repo::EA_DIR_REL])?;
    let decisions = format!("{}decisions.jsonl", Repo::SEAL_DIR_REL);
    assert_eq!(
        tracked.lines().collect::<Vec<_>>(),
        [Repo::CONFIG_REL, decisions.as_str()]
    );
    assert_eq!(git(&repo, &["rev-list", "--count", "HEAD"])?.trim(), "1");
    assert_eq!(registry(&home)?["repos"]["ABC"]["main_root"], json!(repo));
    assert_eq!(owner(&repo)?.as_deref(), Some("t1"));
    Ok(())
}

#[test]
fn init_verbs_without_a_hub_exit_4_and_leave_no_ea_folder() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let repo = empty_repo(&scratch.root().join("abc"))?;

    let run = eawf_exits(&home, &repo, &["init", "--yes", "--json"], 4)?;
    assert_eq!(run.refusal()?, "hub_unsupervised");
    let run = eawf_exits(&home, &repo, &["init", "--yes"], 4)?;
    assert!(
        run.stderr().contains("hub not supervised"),
        "{}",
        run.describe()
    );
    assert!(!repo.join(Repo::EA_DIR_REL).exists());
    assert_eq!(registry(&home)?, Value::Null);
    Ok(())
}

#[test]
fn init_verbs_refuse_bare_clones_folders_outside_git_and_taken_codes_keeping_the_registry()
-> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let _hub = TestHub::start(&home)?;
    let first = empty_repo(&scratch.root().join("abc"))?;
    eawf_exits(&home, &first, &["init", "--yes"], 0)?;
    let before = fs::read(home.join(REGISTRY_FILE))?;

    let bare = scratch.folder("bare.git")?;
    git(&bare, &["init", "--quiet", "--bare"])?;
    let run = eawf_exits(&home, &bare, &["init", "--yes"], 1)?;
    assert!(
        run.stderr().contains("bare repository"),
        "{}",
        run.describe()
    );
    assert_eq!(fs::read(home.join(REGISTRY_FILE))?, before, "bare clone");

    let outside = scratch.folder("plain")?;
    let run = eawf_exits(&home, &outside, &["init", "--yes"], 1)?;
    assert!(
        run.stderr().contains("not a git repository"),
        "{}",
        run.describe()
    );
    assert!(!outside.join(Repo::EA_DIR_REL).exists());
    assert_eq!(fs::read(home.join(REGISTRY_FILE))?, before, "outside git");

    let other = empty_repo(&scratch.root().join("elsewhere").join("abc"))?;
    let run = eawf_exits(&home, &other, &["init", "--yes", "--json"], 3)?;
    assert_eq!(run.refusal()?, "project_code_taken");
    assert!(!other.join(Repo::EA_DIR_REL).exists());
    assert_eq!(fs::read(home.join(REGISTRY_FILE))?, before, "taken code");
    Ok(())
}

#[test]
fn init_verbs_dry_run_previews_with_and_without_a_hub_and_writes_nothing() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let repo = empty_repo(&scratch.root().join("abc"))?;

    let run = eawf_exits(&home, &repo, &["init", "--dry-run", "--json"], 0)?;
    let preview = run.json()?;
    assert_eq!(preview["result"]["code"], "ABC", "{preview}");
    assert_eq!(preview["result"]["registry_checked"], false, "{preview}");
    assert!(!repo.join(Repo::EA_DIR_REL).exists());

    let hub = TestHub::start(&home)?;
    let run = eawf_exits(&home, &repo, &["init", "--dry-run"], 0)?;
    assert!(
        run.stdout().contains("would register ABC"),
        "{}",
        run.describe()
    );
    assert!(!repo.join(Repo::EA_DIR_REL).exists());
    assert_eq!(registry(&home)?, Value::Null);
    drop(hub);
    Ok(())
}

#[test]
fn init_verbs_refuse_to_ask_without_a_terminal_and_write_nothing() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let _hub = TestHub::start(&home)?;
    let repo = empty_repo(&scratch.root().join("abc"))?;

    let run = eawf_exits(&home, &repo, &["init", "--json"], 1)?;
    assert_eq!(run.refusal()?, "usage_error");
    assert!(!repo.join(Repo::EA_DIR_REL).exists());
    Ok(())
}

#[test]
fn init_verbs_refuse_to_prompt_under_no_input_with_exit_6_and_write_nothing() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let _hub = TestHub::start(&home)?;
    let repo = empty_repo(&scratch.root().join("abc"))?;

    let run = eawf_exits(&home, &repo, &["init", "--no-input", "--json"], 6)?;
    let envelope = run.json()?;
    assert_eq!(envelope["exit_name"], "NEEDS_OPERATOR", "{envelope}");
    assert_eq!(envelope["errors"], json!([]), "{envelope}");
    let run = eawf_exits(&home, &repo, &["init", "--no-input"], 6)?;
    assert!(run.stderr().contains("--no-input"), "{}", run.describe());
    assert!(!repo.join(Repo::EA_DIR_REL).exists());
    assert_eq!(registry(&home)?, Value::Null);
    Ok(())
}

// ------------------------------------------------------------ repo verbs

#[test]
fn repo_verbs_resolve_a_linked_worktree_to_its_main_checkout() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let hub = TestHub::start(&home)?;
    let main = managed(&scratch, "abc", "ABC")?;
    let linked = scratch.root().join("abc-linked");
    git(
        &main,
        &["worktree", "add", "--quiet", "-b", "side", arg(&linked)?],
    )?;

    eawf_exits(&home, &linked, &["repo", "add", arg(&linked)?], 0)?;
    assert_eq!(registry(&home)?["repos"]["ABC"]["main_root"], json!(main));

    let listed = eawf_exits(&home, &linked, &["repo", "list", "--json"], 0)?.json()?;
    let rows = listed["result"]["rows"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert_eq!(rows.len(), 1, "{listed}");
    assert_eq!(rows[0]["key"], "ABC");
    assert_eq!(
        rows[0]["facts"]["main_root"],
        json!(main.display().to_string())
    );
    let text = eawf_exits(&home, &linked, &["repo", "list"], 0)?.stdout();
    assert!(
        text.contains("ABC") && text.contains(&main.display().to_string()),
        "{text}"
    );

    let status = hub.call("daemon.status", &json!({ "cwd": linked }))?;
    assert!(status["native"].is_object(), "{status}");

    let porcelain = git(&linked, &["status", "--porcelain"])?;
    let run = eawf_exits(&home, &linked, &["init", "--yes"], 1)?;
    assert!(
        run.stderr().contains("linked worktree"),
        "{}",
        run.describe()
    );
    assert_eq!(git(&linked, &["status", "--porcelain"])?, porcelain);
    Ok(())
}

#[test]
fn repo_verbs_refuse_a_second_clone_then_move_the_registration_to_it() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let hub = TestHub::start(&home)?;
    let first = managed(&scratch, "abc", "ABC")?;
    eawf_exits(&home, &first, &["repo", "add", "."], 0)?;
    let clone = scratch.root().join("abc-clone");
    git(
        &scratch.root(),
        &["clone", "--quiet", arg(&first)?, arg(&clone)?],
    )?;

    let run = eawf_exits(&home, &clone, &["repo", "add", ".", "--json"], 3)?;
    assert_eq!(run.refusal()?, "project_code_taken");

    let run = eawf_exits(
        &home,
        &scratch.root(),
        &["repo", "move", "ABC", arg(&clone)?],
        0,
    )?;
    assert!(run.stdout().contains("moved ABC"), "{}", run.describe());
    assert_eq!(registry(&home)?["repos"]["ABC"]["main_root"], json!(clone));
    assert_eq!(owner(&clone)?.as_deref(), Some("t1"));
    assert_eq!(owner(&first)?, None);
    let status = hub.call("daemon.status", &json!({ "cwd": clone }))?;
    assert!(status["native"].is_object(), "{status}");
    Ok(())
}

#[test]
fn repo_verbs_remove_releases_ownership_and_leaves_git_status_unchanged() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let _hub = TestHub::start(&home)?;
    let repo = managed(&scratch, "abc", "ABC")?;
    eawf_exits(&home, &repo, &["repo", "add", "."], 0)?;
    assert_eq!(owner(&repo)?.as_deref(), Some("t1"));
    let porcelain = git(&repo, &["status", "--porcelain"])?;

    let run = eawf_exits(&home, &repo, &["repo", "remove", "ABC"], 0)?;
    assert!(run.stdout().contains("removed ABC"), "{}", run.describe());
    assert_eq!(owner(&repo)?, None);
    assert_eq!(git(&repo, &["status", "--porcelain"])?, porcelain);
    assert!(registry(&home)?["repos"].get("ABC").is_none());

    let run = eawf_exits(&home, &repo, &["repo", "remove", "ABC", "--json"], 1)?;
    assert_eq!(run.refusal()?, "repo_not_registered");
    let run = eawf_exits(&home, &repo, &["repo", "remove", "abc", "--json"], 1)?;
    assert_eq!(run.refusal()?, "usage_error");
    Ok(())
}

#[test]
fn repo_verbs_remove_exits_3_with_child_scope_active_while_a_run_is_live() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let hub = TestHub::start(&home)?;
    let repo = managed(&scratch, "abc", "ABC")?;
    eawf_exits(&home, &repo, &["repo", "add", "."], 0)?;
    let porcelain = git(&repo, &["status", "--porcelain"])?;
    start_run(&hub, &repo, "ABC")?;

    let run = eawf_exits(&home, &repo, &["repo", "remove", "ABC", "--json"], 3)?;
    assert_eq!(run.refusal()?, "child_scope_active");
    let run = eawf_exits(&home, &repo, &["repo", "remove", "ABC"], 3)?;
    assert!(run.stderr().contains(RUN), "{}", run.describe());
    assert_eq!(owner(&repo)?.as_deref(), Some("t1"));
    assert!(registry(&home)?["repos"].get("ABC").is_some());

    end_run(&hub, &repo)?;
    let run = eawf_exits(&home, &repo, &["repo", "remove", "ABC"], 0)?;
    assert!(run.stdout().contains("removed ABC"), "{}", run.describe());
    assert_eq!(owner(&repo)?, None);
    assert_eq!(git(&repo, &["status", "--porcelain"])?, porcelain);
    assert!(registry(&home)?["repos"].get("ABC").is_none());
    Ok(())
}

#[test]
fn repo_verbs_prune_lists_missing_entries_and_removes_them_with_yes() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let _hub = TestHub::start(&home)?;
    let kept = managed(&scratch, "abc", "ABC")?;
    let gone = managed(&scratch, "def", "DEF")?;
    eawf_exits(&home, &kept, &["repo", "add", "."], 0)?;
    eawf_exits(&home, &gone, &["repo", "add", "."], 0)?;

    let run = eawf_exits(&home, &kept, &["repo", "prune"], 0)?;
    assert!(
        run.stdout().contains("no registered repository is missing"),
        "{}",
        run.describe()
    );

    fs::remove_dir_all(&gone)?;
    let run = eawf_exits(&home, &kept, &["repo", "prune"], 0)?;
    assert!(run.stdout().contains("missing: DEF"), "{}", run.describe());
    assert!(registry(&home)?["repos"].get("DEF").is_some());

    let pruned = eawf_exits(&home, &kept, &["repo", "prune", "--yes", "--json"], 0)?.json()?;
    assert_eq!(pruned["result"]["removed"], json!(["DEF"]), "{pruned}");
    let after = registry(&home)?;
    assert!(after["repos"].get("DEF").is_none() && after["repos"].get("ABC").is_some());
    Ok(())
}

// ----------------------------------------------- workspace and hand-over

#[test]
fn workspace_handover_verbs_add_and_change_members_with_the_spec_exits() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let _hub = TestHub::start(&home)?;
    let abc = managed(&scratch, "abc", "ABC")?;
    let def = managed(&scratch, "def", "DEF")?;
    eawf_exits(&home, &abc, &["repo", "add", "."], 0)?;
    eawf_exits(&home, &def, &["repo", "add", "."], 0)?;
    let at = scratch.root();

    let run = eawf_exits(
        &home,
        &at,
        &["workspace", "add", "GHI", "--member", "ABC"],
        0,
    )?;
    assert!(
        run.stdout().contains("workspace GHI: ABC"),
        "{}",
        run.describe()
    );
    let refused = |args: &[&str], exit: i32| -> TestResult<String> {
        let mut args = args.to_vec();
        args.push("--json");
        eawf_exits(&home, &at, &args, exit)?.refusal()
    };
    assert_eq!(
        refused(&["workspace", "add", "GHI", "--member", "DEF"], 3)?,
        "workspace_already_registered"
    );
    assert_eq!(
        refused(&["workspace", "add", "JKL", "--member", "ABC"], 3)?,
        "cross_workspace_mutation_forbidden"
    );
    assert_eq!(
        refused(&["workspace", "add", "ghi", "--member", "ABC"], 2)?,
        "schema_validation_failed"
    );
    assert_eq!(
        refused(&["workspace", "member", "remove", "NOPE", "ABC"], 1)?,
        "workspace_not_registered"
    );
    assert_eq!(
        refused(&["workspace", "member", "remove", "GHI", "DEF"], 1)?,
        "project_not_member"
    );

    let status = eawf_exits(&home, &abc, &["workspace", "status"], 0)?.stdout();
    assert!(
        status.contains("ABC") && !status.contains("DEF"),
        "{status}"
    );
    let named = eawf_exits(&home, &at, &["-w", arg(&abc)?, "workspace", "status"], 0)?.stdout();
    assert_eq!(named, status, "-w names the checkout");
    let listed = eawf_exits(&home, &at, &["workspace", "list"], 0)?.stdout();
    assert_eq!(listed, "GHI: ABC\n");
    eawf_exits(&home, &at, &["workspace", "status", "NOPE"], 1)?;
    assert_eq!(
        refused(&["workspace", "status", "NOPE"], 1)?,
        "workspace_not_registered"
    );

    let run = eawf_exits(
        &home,
        &at,
        &["workspace", "member", "remove", "GHI", "ABC"],
        0,
    )?;
    assert!(
        run.stdout().contains("workspace GHI deleted"),
        "{}",
        run.describe()
    );
    let rows = eawf_exits(&home, &at, &["repo", "list", "--json"], 0)?.json()?;
    let abc_row = rows["result"]["rows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["key"] == "ABC"))
        .cloned()
        .ok_or("no ABC row")?;
    assert!(abc_row["facts"].get("workspace").is_none(), "{abc_row}");
    assert_eq!(registry(&home)?["repos"]["ABC"]["workspace"], Value::Null);
    Ok(())
}

#[test]
fn workspace_handover_verbs_hand_over_to_t2_and_refuse_unknown_targets_and_codes() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let _hub = TestHub::start(&home)?;
    let abc = managed(&scratch, "abc", "ABC")?;
    let def = managed(&scratch, "def", "DEF")?;
    eawf_exits(&home, &abc, &["repo", "add", "."], 0)?;

    let run = eawf_exits(
        &home,
        &abc,
        &["repo", "move", "ABC", arg(&def)?, "--json"],
        2,
    )?;
    assert_eq!(run.refusal()?, "schema_validation_failed");
    assert_eq!(registry(&home)?["repos"]["ABC"]["main_root"], json!(abc));

    let run = eawf_exits(
        &home,
        &abc,
        &["repo", "handover", "ABC", "--to", "nope", "--json"],
        4,
    )?;
    assert_eq!(run.refusal()?, "owner_instance_missing");
    assert_eq!(owner(&abc)?.as_deref(), Some("t1"));

    let run = eawf_exits(&home, &abc, &["repo", "handover", "ABC", "--to", "t1"], 0)?;
    assert!(
        run.stdout().contains("ABC is already owned by t1"),
        "{}",
        run.describe()
    );

    let run = eawf_exits(&home, &abc, &["repo", "handover", "ABC", "--to", "t2"], 0)?;
    assert!(
        run.stdout().contains("handed ABC from t1 to t2"),
        "{}",
        run.describe()
    );
    assert_eq!(owner(&abc)?.as_deref(), Some("t2"));
    assert!(registry(&home)?["repos"].get("ABC").is_none());
    Ok(())
}

#[test]
fn workspace_handover_verbs_hand_over_exits_3_while_a_run_is_live_then_0_to_t2() -> TestResult {
    let scratch = Scratch::new()?;
    let home = scratch.home("t1");
    let hub = TestHub::start(&home)?;
    let abc = managed(&scratch, "abc", "ABC")?;
    eawf_exits(&home, &abc, &["repo", "add", "."], 0)?;
    start_run(&hub, &abc, "ABC")?;

    let run = eawf_exits(
        &home,
        &abc,
        &["repo", "handover", "ABC", "--to", "t2", "--json"],
        3,
    )?;
    assert_eq!(run.refusal()?, "child_scope_active");
    let run = eawf_exits(&home, &abc, &["repo", "handover", "ABC", "--to", "t2"], 3)?;
    assert!(run.stderr().contains(RUN), "{}", run.describe());
    assert_eq!(owner(&abc)?.as_deref(), Some("t1"));
    assert!(registry(&home)?["repos"].get("ABC").is_some());

    end_run(&hub, &abc)?;
    let run = eawf_exits(&home, &abc, &["repo", "handover", "ABC", "--to", "t2"], 0)?;
    assert!(
        run.stdout().contains("handed ABC from t1 to t2"),
        "{}",
        run.describe()
    );
    assert_eq!(owner(&abc)?.as_deref(), Some("t2"));
    assert!(registry(&home)?["repos"].get("ABC").is_none());
    Ok(())
}
