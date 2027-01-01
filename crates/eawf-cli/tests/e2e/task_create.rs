//! `eawf task create --effort-bucket` through the built binary against a
//! real hub in a test home: the bucket reaches the Task row, and a dispatch
//! of the Task matches the route sized for it. The `codex` on the hub's
//! `PATH` is a fake that exits at once, so no real one runs.
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::process::command;
use eawf_layout::{Class, Endpoint, GITIGNORE_BLOCK, Repo, RuntimeKind};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use eawf_testkit::{Client, TestHome};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The Task the tests create.
const TASK: &str = "ABC-0001";

/// The hub's registry file in its home.
const REGISTRY_FILE: &str = "registry.json";

/// The user layer whose extra small implement Tasks run on Codex.
const USER_LAYER: &str = "schema_version = \"2.0\"\n[routing.routes]\n\
     \"implement@XS\" = { provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"high\" }\n";

/// The program the Linux jail starts, without which the hub opens no Run.
const BWRAP: &str = "/usr/bin/bwrap";

/// How long the hub may take to answer ready, and to record a launch.
const WAIT: Duration = Duration::from_secs(20);

fn git(dir: &Path, args: &[&str]) -> TestResult {
    let output = command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("git {}: {output:?}", args.join(" ")).into())
    }
}

/// A hub over one managed repository of project `ABC`, whose operator is
/// signed in to Codex; dropping it kills the hub.
struct World {
    child: Child,
    home: TestHome,
    repo: Repo,
    _scratch: TempDir,
}

impl World {
    fn new() -> TestResult<Self> {
        let scratch = TempDir::new()?;
        let root = fs::canonicalize(scratch.path())?;
        let repo = managed(&root.join("main"))?;
        let home = TestHome::new()?;
        register(&home, &repo.main_root)?;
        let config = &home.roots().config;
        fs::create_dir_all(config)?;
        fs::write(config.join("config.toml"), USER_LAYER)?;

        let operator = root.join("operator");
        fs::create_dir_all(operator.join(".codex"))?;
        fs::write(operator.join(".codex").join("auth.json"), "{}")?;
        let bin = root.join("bin");
        fs::create_dir_all(&bin)?;
        let codex = bin.join("codex");
        fs::write(&codex, "#!/bin/sh\nexit 1\n")?;
        fs::set_permissions(&codex, fs::Permissions::from_mode(0o755))?;
        let path = std::env::join_paths([&bin, Path::new("/usr/bin"), Path::new("/bin")])?;

        let child = home
            .eawfd()
            .env("PATH", path)
            .env("HOME", operator)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .spawn()?;
        let world = Self {
            child,
            home,
            repo,
            _scratch: scratch,
        };
        let Endpoint::Socket(socket) = &world.home.roots().endpoint else {
            return Err("a test home has a socket".into());
        };
        until("eawfd answers ready", || {
            Ok(Client::connect(socket)
                .and_then(|mut client| client.call("daemon.ping", &json!({})))
                .is_ok_and(|answer| answer["result"]["state"] == "ready")
                .then_some(()))
        })?;
        Ok(world)
    }

    /// Runs `eawf` with `args` in the repository against the hub.
    fn eawf(&self, args: &[&str]) -> TestResult<Output> {
        let mut eawf = command(env!("CARGO_BIN_EXE_eawf"));
        Ok(self
            .home
            .select(&mut eawf)
            .args(args)
            .current_dir(&self.repo.main_root)
            .env_remove("EAWF_ROOT")
            .stdin(Stdio::null())
            .output()?)
    }

    /// Runs `eawf task create` for [`TASK`] with the bucket `bucket`.
    fn create(&self, bucket: &str) -> TestResult<Output> {
        self.eawf(&[
            "--json",
            "task",
            "create",
            TASK,
            "--title",
            "Size it",
            "--intent",
            "Small work.",
            "--effort-bucket",
            bucket,
            "--actor",
            "operator:OP-0001",
        ])
    }

    /// What the hub says its Runs wait for, and the memory it decides on, for
    /// the text of a failure.
    fn admission(&self) -> String {
        match self.home.queue(&self.repo.main_root) {
            Ok(told) => format!("admission: {told}"),
            Err(error) => format!("admission: {error}"),
        }
    }

    /// The data of every `run.launch` in the repository's log.
    fn launches(&self) -> TestResult<Vec<Value>> {
        let mut launches = Vec::new();
        for entry in fs::read_dir(self.repo.runtime(RuntimeKind::Log)?)? {
            for line in fs::read_to_string(entry?.path())?.lines() {
                // The hub may be halfway through the last line.
                let Ok(record) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                if record["kind"] == "run.launch" {
                    launches.push(record["data"].clone());
                }
            }
        }
        Ok(launches)
    }
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Polls `ready` until it gives a value; `what` names it when none comes
/// within [`WAIT`].
fn until<T>(what: &str, mut ready: impl FnMut() -> TestResult<Option<T>>) -> TestResult<T> {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(value) = ready()? {
            return Ok(value);
        }
        if Instant::now() > deadline {
            return Err(format!("not within {} s: {what}", WAIT.as_secs()).into());
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Makes `dir` a managed repository of project `ABC` on a Milestone
/// branch, its files committed.
fn managed(dir: &Path) -> TestResult<Repo> {
    fs::create_dir_all(dir)?;
    git(
        dir,
        &["init", "--quiet", "--initial-branch=feature/abc-v0.1"],
    )?;
    git(dir, &["config", "user.name", "eawf fixture"])?;
    git(dir, &["config", "user.email", ""])?;
    let repo = Repo {
        main_root: dir.to_path_buf(),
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
    fs::write(dir.join(".gitignore"), GITIGNORE_BLOCK)?;
    git(dir, &["add", "--all"])?;
    git(dir, &["commit", "--quiet", "-m", "chore: fixture"])?;
    Ok(repo)
}

/// Writes the registry of `home` holding the repository at `root`.
fn register(home: &TestHome, root: &Path) -> TestResult {
    let common_dir: PathBuf = root.join(".git");
    let mut registry = Registry::default();
    registry.repos.insert(
        "ABC".to_owned(),
        RepoEntry {
            code: "ABC".parse()?,
            repo_id: repo_id(&common_dir)?,
            main_root: root.to_path_buf(),
            common_dir: Some(common_dir),
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        },
    );
    registry.write(&home.roots().hub_home.join(REGISTRY_FILE))?;
    Ok(())
}

/// The one JSON document `output` holds on stdout.
fn document(output: &Output) -> TestResult<Value> {
    serde_json::from_slice(&output.stdout).map_err(|error| format!("{error}: {output:?}").into())
}

#[test]
fn effort_bucket_reaches_the_run_launch_selector() -> TestResult {
    let world = World::new()?;

    let refused = world.create("XXL")?;
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    let error = &document(&refused)?["errors"][0];
    assert_eq!(error["code"], "schema_validation_failed", "{error}");
    assert_eq!(error["remediation"], "valid values: XS, S, M, L, XL");

    let created = world.create("XS")?;
    assert_eq!(created.status.code(), Some(0), "{created:?}");
    let shown = document(&world.eawf(&["--json", "task", "show", TASK])?)?;
    let task = &shown["result"]["record"]["detail"]["task"];
    assert_eq!(task["effort_bucket"], "XS", "{shown}");
    let text = String::from_utf8(world.eawf(&["task", "show", TASK])?.stdout)?;
    assert!(
        text.lines().any(|line| line == "effort_bucket: XS"),
        "{text}"
    );

    // Off Linux the hub's own memory reading or a jail back end not built
    // there may hold the Run, so the launch is proved on Linux.
    if !cfg!(target_os = "linux") {
        return Ok(());
    }
    let dispatched = world.eawf(&["--json", "run", "dispatch", TASK])?;
    let answer = document(&dispatched)?;
    if !Path::new(BWRAP).is_file() {
        let error = &answer["errors"][0];
        assert!(!dispatched.status.success(), "{answer}");
        assert_eq!(error["code"], "jail_unavailable", "{answer}");
        assert!(
            error["message"]
                .as_str()
                .is_some_and(|text| text.contains(BWRAP)),
            "{answer}"
        );
        assert_eq!(world.launches()?, Vec::<Value>::new(), "{answer}");
        return Ok(());
    }
    assert_eq!(
        dispatched.status.code(),
        Some(0),
        "{answer}\n{}",
        world.admission()
    );
    let run = answer["result"]["run"].as_str().ok_or("no Run")?;
    let launch = until("the Run records its launch", || {
        Ok(world
            .launches()?
            .into_iter()
            .find(|launch| launch["run"] == run))
    })
    .map_err(|error| format!("{error}\n{}", world.admission()))?;
    assert_eq!(launch["selector"], "implement@XS", "{launch}");
    assert_eq!(launch["provider"], "codex", "{launch}");
    Ok(())
}
