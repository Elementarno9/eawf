//! `eawf config`, `eawf hub` and `eawf store upgrade` through the built
//! binary: the config verbs over the layer files and `config.propose`,
//! the hub verbs over fake `systemctl` and `launchctl` programs on `PATH`
//! in a test home, and a hub started by the test supervisor on the first
//! connection. No test installs a real unit or starts a user service.
#![cfg(unix)]

use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use eawf_layout::{Class, Endpoint, Env, Instance, Repo, SOCKET_PATH_LIMIT, System, User};
use eawf_model::keys::TaskKey;
use eawf_model::status::{Lifecycle as _, TaskStatus};
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::{Body, TaskStatusSet, WriterInfo};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use eawf_testkit::supervisor::Supervisor;
use eawf_testkit::{Hub, TestHome};
use serde_json::Value;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

/// A fake supervisor program: it logs each call, one line of arguments,
/// to `calls` beside itself, and exits 1 for `launchctl print`, which
/// reports the agent not loaded.
const FAKE_TOOL: &str = r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/calls"
[ "$1" = print ] && exit 1
exit 0
"#;

/// The run of one `eawf` command line.
struct Run {
    output: Output,
}

impl Run {
    fn code(&self) -> Option<i32> {
        self.output.status.code()
    }

    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.output.stdout).into_owned()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.output.stderr).into_owned()
    }

    fn json(&self) -> Result<Value, Box<dyn Error>> {
        Ok(serde_json::from_slice(&self.output.stdout)?)
    }
}

/// The variables that mark an agent session.
const AGENT_SESSIONS: [&str; 2] = ["CLAUDECODE", "CODEX_THREAD_ID"];

/// Runs `eawf` in `dir` against the test home `home`, outside any agent
/// session but one `env` marks, with `env` added.
fn eawf(
    dir: &Path,
    home: &Path,
    args: &[&str],
    env: &[(&str, OsString)],
) -> Result<Run, Box<dyn Error>> {
    let mut command = eawf_layout::process::command(env!("CARGO_BIN_EXE_eawf"));
    command
        .args(args)
        .current_dir(dir)
        .env("EAWF_HOME", home)
        .env_remove("EAWF_INSTANCE")
        .env_remove("EAWF_ROOT")
        .stdin(Stdio::null());
    for session in AGENT_SESSIONS {
        command.env_remove(session);
    }
    for (name, value) in env {
        command.env(name, value);
    }
    Ok(Run {
        output: command.output()?,
    })
}

/// A folder holding fake `systemctl` and `launchctl`, a home and an XDG
/// configuration folder for one hub verb, and the environment that puts
/// them in place.
struct FakeSupervisor {
    dir: TempDir,
}

impl FakeSupervisor {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        for tool in ["systemctl", "launchctl"] {
            let path = dir.path().join("bin").join(tool);
            fs::create_dir_all(dir.path().join("bin"))?;
            fs::write(&path, FAKE_TOOL)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }
        fs::create_dir_all(dir.path().join("home"))?;
        Ok(Self { dir })
    }

    fn env(&self) -> Result<Vec<(&'static str, OsString)>, Box<dyn Error>> {
        let mut path = OsString::from(self.dir.path().join("bin"));
        if let Some(inherited) = std::env::var_os("PATH") {
            path.push(":");
            path.push(inherited);
        }
        Ok(vec![
            ("PATH", path),
            ("HOME", self.dir.path().join("home").into_os_string()),
            (
                "XDG_CONFIG_HOME",
                self.dir.path().join("xdg").into_os_string(),
            ),
        ])
    }

    /// Every call the fake programs took, one line each.
    fn calls(&self) -> Vec<String> {
        fs::read_to_string(self.dir.path().join("bin").join("calls"))
            .map(|text| text.lines().map(str::to_owned).collect())
            .unwrap_or_default()
    }

    /// The folder the supervisor of this system reads its units from.
    fn units(&self) -> PathBuf {
        if cfg!(target_os = "macos") {
            self.dir.path().join("home/Library/LaunchAgents")
        } else {
            self.dir.path().join("xdg/systemd/user")
        }
    }
}

/// The `bin_dir` of the home's install record.
fn bin_dir(home: &TestHome) -> Result<PathBuf, Box<dyn Error>> {
    let record: Value = serde_json::from_slice(&fs::read(home.path().join("instance.json"))?)?;
    Ok(PathBuf::from(
        record["bin_dir"].as_str().ok_or("no bin_dir")?,
    ))
}

fn socket(home: &TestHome) -> Result<PathBuf, Box<dyn Error>> {
    match &home.roots().endpoint {
        Endpoint::Socket(path) => Ok(path.clone()),
        Endpoint::Pipe(_) => Err("a test home has a socket".into()),
    }
}

/// Whether a hub holds the lock on the home's `hub.json`.
fn hub_runs(home: &TestHome) -> Result<bool, Box<dyn Error>> {
    let file = match File::open(&home.roots().hub_json) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error.into()),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

fn git_init(dir: &Path) -> TestResult {
    let status = eawf_layout::process::command("git")
        .arg("-C")
        .arg(dir)
        .args(["init", "--quiet", "--initial-branch=main"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .status()?;
    if status.success() {
        Ok(())
    } else {
        Err("git init failed".into())
    }
}

/// A managed main checkout of project `code` in `parent`, with
/// `repository` as its repository file.
fn managed(parent: &Path, code: &str, repository: &str) -> Result<Repo, Box<dyn Error>> {
    let main = parent.join("main");
    fs::create_dir_all(&main)?;
    git_init(&main)?;
    let repo = Repo {
        main_root: fs::canonicalize(main)?,
        class: Class::Managed,
    };
    if let Some(folder) = repo.decisions().parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(repo.decisions(), "")?;
    fs::write(
        repo.config(),
        format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{code}\"\n{repository}"),
    )?;
    Ok(repo)
}

/// Makes the store of `repo` format 2, with one record, and registers it
/// in `home` as `code`.
fn register(home: &TestHome, repo: &Repo, code: &str) -> TestResult {
    let writer = WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: Instance::parse(home.instance())?,
    };
    Log::open(repo, code.parse()?, writer, |_| {})?.append(NewRecord {
        actor: "operator:OP-0001".to_owned(),
        body: Body::TaskStatus(TaskStatusSet {
            task: format!("{code}-0001").parse::<TaskKey>()?,
            status: TaskStatus::ALL[0],
            request: None,
        }),
    })?;
    let common_dir = repo.main_root.join(".git");
    let entry = RepoEntry {
        code: code.parse()?,
        repo_id: repo_id(&common_dir)?,
        main_root: repo.main_root.clone(),
        common_dir: Some(common_dir),
        workspace: None,
        registered_at: "2026-01-01T00:00:00Z".parse()?,
    };
    Registry {
        repos: [(code.to_owned(), entry)].into_iter().collect(),
        ..Registry::default()
    }
    .write(&home.roots().hub_home.join("registry.json"))?;
    Ok(())
}

#[test]
fn config_verbs_set_of_an_unknown_key_exits_2_naming_the_nearest_key() -> TestResult {
    let hub = Hub::spawn()?;
    let dir = tempfile::tempdir()?;
    let home = hub.home().path();

    let json = eawf(
        dir.path(),
        home,
        &["config", "set", "foo.bar", "1", "--json"],
        &[],
    )?;
    let text = eawf(dir.path(), home, &["config", "set", "foo.bar", "1"], &[])?;

    assert_eq!(json.code(), Some(2), "{}", json.stderr());
    let document = json.json()?;
    assert_eq!(document["status"], "refused");
    assert_eq!(document["operation"], "config set");
    let error = &document["errors"][0];
    assert_eq!(error["code"], "schema_validation_failed");
    assert_eq!(error["entity_ref"], "foo.bar");
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.contains("nearest valid key: ")),
        "{error}"
    );
    assert_eq!(text.code(), Some(2));
    assert!(
        text.stderr().contains("nearest valid key: "),
        "{}",
        text.stderr()
    );
    assert!(text.stderr().ends_with("exit_code: 2 (VALIDATION_ERROR)\n"));
    Ok(())
}

#[test]
fn config_verbs_edit_under_no_input_exits_6_needing_the_operator() -> TestResult {
    let home = tempfile::tempdir()?;
    let dir = tempfile::tempdir()?;
    // An editor that would fail the test if it ran.
    let editor = [("VISUAL", OsString::from("false"))];

    let json = eawf(
        dir.path(),
        home.path(),
        &["config", "edit", "--user", "--no-input", "--json"],
        &editor,
    )?;
    let text = eawf(
        dir.path(),
        home.path(),
        &["config", "edit", "--user", "--no-input"],
        &editor,
    )?;

    assert_eq!(json.code(), Some(6), "{}", json.stderr());
    let document = json.json()?;
    assert_eq!(document["status"], "refused", "{document}");
    assert_eq!(document["exit_name"], "NEEDS_OPERATOR", "{document}");
    assert_eq!(document["errors"], Value::Array(Vec::new()), "{document}");
    assert_eq!(text.code(), Some(6));
    assert!(text.stderr().contains("--no-input"), "{}", text.stderr());
    assert!(text.stderr().ends_with("exit_code: 6 (NEEDS_OPERATOR)\n"));
    Ok(())
}

#[test]
fn config_verbs_refuse_a_value_in_a_layer_its_scope_excludes() -> TestResult {
    let home = tempfile::tempdir()?;
    let user_scoped = tempfile::tempdir()?;
    let in_repository = managed(
        user_scoped.path(),
        "ABC",
        "\n[accounts.claude]\nauth = \"subscription\"\n",
    )?;
    let local_scoped = tempfile::tempdir()?;
    let in_local = managed(local_scoped.path(), "ABC", "")?;
    fs::create_dir_all(in_local.main_root.join(Repo::LOCAL_DIR_REL))?;
    fs::write(
        in_local.main_root.join(Repo::LOCAL_CONFIG_REL),
        "schema_version = \"2.0\"\n\n[local]\nscratch_root = \"/scratch\"\n",
    )?;

    for (repo, key, file) in [
        (&in_repository, "accounts.claude.auth", Repo::CONFIG_REL),
        (&in_local, "local.scratch_root", Repo::LOCAL_CONFIG_REL),
    ] {
        let get = eawf(
            &repo.main_root,
            home.path(),
            &["config", "get", "hub.max_runs", "--json"],
            &[],
        )?;
        let check = eawf(
            &repo.main_root,
            home.path(),
            &["config", "check", "--json"],
            &[],
        )?;
        let list = eawf(&repo.main_root, home.path(), &["config", "list"], &[])?;

        assert_eq!(get.code(), Some(2), "{key}: {}", get.stderr());
        let refused = &get.json()?["errors"][0];
        assert_eq!(refused["code"], "config_layer_refused", "{key}");
        assert_eq!(refused["entity_ref"], key);
        assert_eq!(check.code(), Some(2), "{key}");
        let finding = &check.json()?["result"]["findings"][0];
        assert_eq!(finding["code"], "config_layer_refused", "{key}");
        assert_eq!(finding["file"], file);
        assert_eq!(list.code(), Some(2), "{key}");
        assert!(
            list.stderr().contains("config_layer_refused: "),
            "{}",
            list.stderr()
        );
    }
    Ok(())
}

/// Collects the path of every object schema in `schema` whose
/// `additionalProperties` is not `false`.
fn open_objects(schema: &Value, path: &str, open: &mut Vec<String>) {
    match schema {
        Value::Object(map) => {
            let object =
                map.get("type") == Some(&Value::from("object")) || map.contains_key("properties");
            if object && map.get("additionalProperties") != Some(&Value::Bool(false)) {
                open.push(path.to_owned());
            }
            for (key, value) in map {
                open_objects(value, &format!("{path}/{key}"), open);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                open_objects(item, &format!("{path}/{index}"), open);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

#[test]
fn config_verbs_schema_of_the_repository_file_closes_every_object() -> TestResult {
    let home = tempfile::tempdir()?;
    let dir = tempfile::tempdir()?;

    let run = eawf(
        dir.path(),
        home.path(),
        &["config", "schema", "--scope", "repo"],
        &[],
    )?;

    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let schema = run.json()?;
    let mut open = Vec::new();
    open_objects(&schema, "", &mut open);
    assert_eq!(open, Vec::<String>::new());
    assert!(schema["properties"]["project"].is_object(), "{schema}");
    Ok(())
}

#[test]
fn hub_verbs_install_writes_and_enables_the_units_from_the_records_bin_dir() -> TestResult {
    let home = TestHome::new()?;
    let fake = FakeSupervisor::new()?;
    let bin_dir = bin_dir(&home)?;
    let instance = home.instance().to_owned();

    let run = eawf(home.path(), home.path(), &["hub", "install"], &fake.env()?)?;

    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let eawfd = bin_dir.join("eawfd").display().to_string();
    if cfg!(target_os = "macos") {
        let plist = fake.units().join(format!("dev.eawf.hub.{instance}.plist"));
        assert!(fs::read_to_string(&plist)?.contains(&format!("<string>{eawfd}</string>")));
        let calls = fake.calls();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[2].starts_with("bootstrap gui/"), "{calls:?}");
    } else {
        let service =
            fs::read_to_string(fake.units().join(format!("eawf-hub@{instance}.service")))?;
        assert!(
            service.contains(&format!("ExecStart=\"{eawfd}\" --instance {instance}\n")),
            "{service}"
        );
        let socket_unit =
            fs::read_to_string(fake.units().join(format!("eawf-hub@{instance}.socket")))?;
        assert!(socket_unit.contains(&format!("ListenStream={}\n", socket(&home)?.display())));
        assert_eq!(
            fake.calls(),
            [
                "--user daemon-reload".to_owned(),
                format!("--user enable --now eawf-hub@{instance}.socket"),
            ]
        );
    }
    let record: Value = serde_json::from_slice(&fs::read(home.path().join("instance.json"))?)?;
    assert_eq!(record["instance"], instance.as_str());
    assert_eq!(record["bin_dir"], bin_dir.display().to_string());
    assert_eq!(record["version"], env!("CARGO_PKG_VERSION"));
    assert!(!hub_runs(&home)?, "install started a hub");
    Ok(())
}

/// The files in the folder the supervisor reads its units from; none
/// when the folder does not exist.
fn unit_files(fake: &FakeSupervisor) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    match fs::read_dir(fake.units()) {
        Ok(entries) => Ok(entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<_, _>>()?),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error.into()),
    }
}

/// A short-root socket folder made by a test, removed on drop: it lies
/// outside every temporary folder.
struct ShortRootFolder(PathBuf);

impl Drop for ShortRootFolder {
    fn drop(&mut self) {
        // Already gone when the test failed before making it.
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn hub_install_refuses_an_unbindable_socket_folder() -> TestResult {
    let parent = tempfile::tempdir()?;
    // Deep enough that eawf-layout moves the socket to a short-root folder.
    let home = parent.path().join("h".repeat(SOCKET_PATH_LIMIT));
    fs::create_dir(&home)?;
    let roots = User {
        system: System::host(),
        env: Env::from_iter([("EAWF_HOME", &home)]),
        home: home.clone(),
    }
    .roots(&Instance::parse("test")?);
    let Endpoint::Socket(socket) = &roots.endpoint else {
        return Err("a test home has a socket".into());
    };
    let folder = socket.parent().ok_or("the socket has no folder")?;
    assert!(!folder.starts_with(&home), "the socket stayed in the home");
    fs::create_dir(folder)?;
    let folder = ShortRootFolder(folder.to_path_buf());
    // Group and others may enter it, so no hub may bind in it.
    fs::set_permissions(&folder.0, fs::Permissions::from_mode(0o755))?;
    let fake = FakeSupervisor::new()?;

    let run = eawf(&home, &home, &["hub", "install", "--json"], &fake.env()?)?;

    assert_eq!(run.code(), Some(4), "{}", run.stderr());
    let error = &run.json()?["errors"][0];
    assert_eq!(error["code"], "hub_unsupervised", "{error}");
    assert_eq!(unit_files(&fake)?, Vec::<PathBuf>::new());
    assert_eq!(fake.calls(), Vec::<String>::new());
    assert!(
        !home.join("instance.json").exists(),
        "install wrote its record before refusing"
    );
    Ok(())
}

#[test]
fn hub_install_rewrites_a_stale_bin_dir() -> TestResult {
    let home = TestHome::new()?;
    let fake = FakeSupervisor::new()?;
    let old = tempfile::tempdir()?;
    let stale = old.path().join("bin");
    let record_path = home.path().join("instance.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&record_path)?)?;
    record["bin_dir"] = Value::from(stale.to_str().ok_or("a path that is not UTF-8")?);
    fs::write(&record_path, record.to_string())?;
    let running = Path::new(env!("CARGO_BIN_EXE_eawf"))
        .parent()
        .ok_or("eawf has no folder")?;

    let run = eawf(home.path(), home.path(), &["hub", "install"], &fake.env()?)?;

    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let recorded = bin_dir(&home)?;
    assert_eq!(fs::canonicalize(&recorded)?, fs::canonicalize(running)?);
    let eawfd = recorded.join("eawfd").display().to_string();
    let units = unit_files(&fake)?
        .iter()
        .map(fs::read_to_string)
        .collect::<Result<Vec<_>, _>>()?;
    assert!(
        units.iter().any(|unit| unit.contains(&eawfd)),
        "no unit names {eawfd}: {units:?}"
    );
    let stale = stale.display().to_string();
    assert!(
        units.iter().all(|unit| !unit.contains(&stale)),
        "a unit names {stale}: {units:?}"
    );
    Ok(())
}

#[test]
fn hub_verbs_restart_drains_the_hub_and_renders_the_units_again() -> TestResult {
    let hub = Hub::spawn()?;
    let home = hub.home();
    let fake = FakeSupervisor::new()?;
    let instance = home.instance().to_owned();
    assert!(hub_runs(home)?);

    let run = eawf(home.path(), home.path(), &["hub", "restart"], &fake.env()?)?;

    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert!(
        run.stdout()
            .starts_with(&format!("hub {instance} drained\n")),
        "{}",
        run.stdout()
    );
    assert!(!hub_runs(home)?, "the drained hub still runs");
    let eawfd = bin_dir(home)?.join("eawfd").display().to_string();
    if cfg!(target_os = "macos") {
        let plist = fake.units().join(format!("dev.eawf.hub.{instance}.plist"));
        assert!(fs::read_to_string(plist)?.contains(&eawfd));
    } else {
        let service =
            fs::read_to_string(fake.units().join(format!("eawf-hub@{instance}.service")))?;
        assert!(service.contains(&eawfd), "{service}");
        assert_eq!(fake.calls()[0], "--user daemon-reload");
    }
    Ok(())
}

#[test]
fn hub_verbs_stop_on_a_stopped_hub_sends_nothing_and_exits_0() -> TestResult {
    let home = TestHome::new()?;
    let fake = FakeSupervisor::new()?;
    // Stands in for the supervisor's listening socket: a connection here
    // would start a hub.
    let socket = socket(&home)?;
    if let Some(folder) = socket.parent() {
        fs::create_dir_all(folder)?;
    }
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;

    let run = eawf(home.path(), home.path(), &["hub", "stop"], &fake.env()?)?;
    let json = eawf(
        home.path(),
        home.path(),
        &["hub", "stop", "--json"],
        &fake.env()?,
    )?;

    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert_eq!(
        run.stdout(),
        format!("hub {} is not running\n", home.instance())
    );
    assert_eq!(json.code(), Some(0));
    assert_eq!(json.json()?["result"]["running"], false);
    let accepted = listener.accept();
    assert!(
        matches!(&accepted, Err(error) if error.kind() == ErrorKind::WouldBlock),
        "hub stop connected: {accepted:?}"
    );
    assert_eq!(fake.calls(), Vec::<String>::new());
    Ok(())
}

/// The parent process id of `pid`, as `ps` reports it.
fn parent_of(pid: u32) -> Result<u32, Box<dyn Error>> {
    let output = eawf_layout::process::command("ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .output()?;
    Ok(String::from_utf8(output.stdout)?.trim().parse()?)
}

#[test]
fn supervised_status_starts_the_stopped_hub_as_a_child_of_the_supervisor() -> TestResult {
    let supervisor = Supervisor::start()?;
    let home = supervisor.home();
    assert_eq!(
        supervisor.hub_pid(),
        None,
        "the hub runs before the first connection"
    );

    let run = eawf(home.path(), home.path(), &["hub", "status", "--json"], &[])?;

    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    let document = run.json()?;
    assert_eq!(document["status"], "ok");
    let pid = document["result"]["pid"].as_u64().ok_or("no pid")?;
    let pid = u32::try_from(pid)?;
    assert_eq!(supervisor.hub_pid(), Some(pid));
    assert_eq!(parent_of(pid)?, std::process::id());
    Ok(())
}

#[test]
fn supervised_status_store_upgrade_of_a_format_2_store_has_nothing_to_upgrade() -> TestResult {
    let home = TestHome::new()?;
    let parent = tempfile::tempdir()?;
    let repo = managed(parent.path(), "ABC", "")?;
    register(&home, &repo, "ABC")?;
    let hub = home.spawn()?;
    let home = hub.home().path();

    let run = eawf(&repo.main_root, home, &["store", "upgrade", "ABC"], &[])?;
    let json = eawf(
        &repo.main_root,
        home,
        &["store", "upgrade", "ABC", "--json"],
        &[],
    )?;

    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert_eq!(run.stdout(), "ABC is at format 2; nothing to upgrade\n");
    let document = json.json()?;
    assert_eq!(document["result"]["from_format"], 2);
    assert_eq!(document["result"]["to_format"], 2);
    Ok(())
}

#[test]
fn config_verbs_set_without_a_value_or_an_item_is_a_usage_error() -> TestResult {
    let home = tempfile::tempdir()?;
    let dir = tempfile::tempdir()?;

    let run = eawf(
        dir.path(),
        home.path(),
        &["config", "set", "hub.max_runs", "--json"],
        &[],
    )?;

    assert_eq!(run.code(), Some(1));
    assert_eq!(run.json()?["errors"][0]["code"], "usage_error");
    Ok(())
}

#[test]
fn config_verbs_set_takes_a_plain_word_and_refuses_one_the_key_does_not_allow() -> TestResult {
    let hub = Hub::spawn()?;
    let home = hub.home();
    let dir = tempfile::tempdir()?;
    let set = |key: &str, value: &str| {
        eawf(
            dir.path(),
            home.path(),
            &["config", "set", "--user", key, value],
            &[],
        )
    };
    let user_file = home.roots().config.join("config.toml");

    for (key, word, line) in [
        (
            "accounts.claude.auth",
            "subscription",
            "auth = \"subscription\"\n",
        ),
        ("providers.claude.driver", "cli", "driver = \"cli\"\n"),
    ] {
        let run = set(key, word)?;
        assert_eq!(run.code(), Some(0), "{key}: {}", run.stderr());
        let text = fs::read_to_string(&user_file)?;
        assert!(text.contains(line), "{text}");
    }

    let written = fs::read_to_string(&user_file)?;
    for (key, word, named) in [
        (
            "accounts.claude.auth",
            "plan",
            &["subscription", "api_key", "none"][..],
        ),
        ("hub.max_runs", "many", &["not a TOML literal"]),
    ] {
        let run = set(key, word)?;
        assert_eq!(run.code(), Some(2), "{key}: {}", run.stdout());
        for name in named {
            assert!(run.stderr().contains(name), "{key}: {}", run.stderr());
        }
        assert_eq!(fs::read_to_string(&user_file)?, written, "{key}");
    }
    Ok(())
}

#[test]
fn hub_verbs_status_without_a_supervisor_exits_4_naming_hub_install() -> TestResult {
    let home = tempfile::tempdir()?;

    let run = eawf(home.path(), home.path(), &["hub", "status"], &[])?;

    assert_eq!(run.code(), Some(4));
    assert_eq!(
        run.stderr(),
        "error: hub not supervised\nhint: run eawf hub install\nexit_code: 4 (DAEMON_UNREACHABLE)\n"
    );
    Ok(())
}

#[test]
fn supervised_status_store_upgrade_refuses_a_code_that_is_not_a_project_code() -> TestResult {
    let home = tempfile::tempdir()?;

    let run = eawf(
        home.path(),
        home.path(),
        &["store", "upgrade", "abc", "--json"],
        &[],
    )?;

    assert_eq!(run.code(), Some(1));
    let error = &run.json()?["errors"][0];
    assert_eq!(error["code"], "usage_error");
    assert_eq!(error["entity_ref"], "abc");
    Ok(())
}

/// Writes an executable editor script into `dir` and returns its path.
fn editor(dir: &Path, script: &str) -> Result<PathBuf, Box<dyn Error>> {
    let path = dir.join("editor");
    fs::write(&path, format!("#!/bin/sh\n{script}\n"))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    Ok(path)
}

#[test]
fn config_verbs_edit_applies_the_saved_copy_through_the_hub() -> TestResult {
    let hub = Hub::spawn()?;
    let home = hub.home();
    let dir = tempfile::tempdir()?;
    let editor = editor(dir.path(), r#"printf '\n[hub]\nmax_runs = 6\n' >> "$1""#)?;
    let env = [("VISUAL", editor.into_os_string())];

    let edit = eawf(dir.path(), home.path(), &["config", "edit", "--user"], &env)?;
    let get = eawf(
        dir.path(),
        home.path(),
        &["config", "get", "hub.max_runs"],
        &[],
    )?;

    assert_eq!(edit.code(), Some(0), "{}", edit.stderr());
    assert!(
        edit.stdout().contains("+max_runs = 6\n"),
        "{}",
        edit.stdout()
    );
    assert!(
        edit.stdout().contains("\nhub.max_runs set in "),
        "{}",
        edit.stdout()
    );
    let user_file = fs::read_to_string(home.roots().config.join("config.toml"))?;
    assert!(user_file.contains("max_runs = 6"), "{user_file}");
    assert_eq!(get.stdout(), "6\n");
    Ok(())
}

/// The refusal of `run`, which an agent session made and only the operator
/// may.
fn assert_operators_alone(run: &Run, session: &str) -> TestResult {
    assert_eq!(run.code(), Some(2), "{}{}", run.stdout(), run.stderr());
    let error = &run.json()?["errors"][0];
    assert_eq!(error["code"], "operator_identity_refused", "{error}");
    let said = error["message"].as_str().unwrap_or_default();
    assert!(said.contains(session), "{said}");
    let fix = error["remediation"].as_str().unwrap_or_default();
    assert!(fix.contains("your own terminal"), "{fix}");
    Ok(())
}

#[test]
fn config_verbs_refuse_a_login_change_of_an_agent_session_before_the_hub() -> TestResult {
    let home = tempfile::tempdir()?;
    let dir = tempfile::tempdir()?;
    for session in AGENT_SESSIONS {
        let env = [(session, OsString::from("1"))];
        for args in [
            &["set", "--user", "accounts.claude.auth", "none"][..],
            &["set", "accounts.codex.auth", "api_key"],
            &["set", "--project", "ABC", "accounts.claude.auth", "none"],
            &["set", "accounts.claude.auth", "--add", "'none'"],
            &["set", "accounts.claude.auth", "--remove", "'none'"],
            &["unset", "--user", "accounts.claude.auth"],
        ] {
            let args = [&["--json", "config"], args].concat();
            let run = eawf(dir.path(), home.path(), &args, &env)?;
            assert_operators_alone(&run, session)?;
        }
        // Any other key goes on to the hub, which does not run here.
        let other = eawf(
            dir.path(),
            home.path(),
            &["--json", "config", "set", "--user", "hub.max_runs", "3"],
            &env,
        )?;
        assert_eq!(other.code(), Some(4), "{}", other.stdout());
    }
    Ok(())
}

#[test]
fn config_verbs_edit_in_an_agent_session_changes_every_key_but_the_login() -> TestResult {
    let hub = Hub::spawn()?;
    let home = hub.home();
    let dir = tempfile::tempdir()?;
    let user_file = home.roots().config.join("config.toml");
    let edit = |script: &str, session: Option<&str>| -> Result<Run, Box<dyn Error>> {
        let mut env = vec![("VISUAL", editor(dir.path(), script)?.into_os_string())];
        env.extend(
            AGENT_SESSIONS
                .into_iter()
                .filter(|variable| Some(*variable) == session)
                .map(|variable| (variable, OsString::from("1"))),
        );
        eawf(
            dir.path(),
            home.path(),
            &["--json", "config", "edit", "--user"],
            &env,
        )
    };
    let login = r#"printf '\n[accounts.claude]\nauth = "subscription"\n' >> "$1""#;
    let both = r#"printf '\n[hub]\nmax_runs = 6\n\n[accounts.claude]\nauth = "none"\n' >> "$1""#;
    let session = Some("CLAUDECODE");

    for script in [login, both] {
        assert_operators_alone(&edit(script, session)?, "CLAUDECODE")?;
    }
    assert!(!fs::read_to_string(&user_file).is_ok_and(|text| text.contains("[hub]")));

    let operators = edit(login, None)?;
    assert_eq!(operators.code(), Some(0), "{}", operators.stdout());
    let written = fs::read_to_string(&user_file)?;
    assert!(written.contains("auth = \"subscription\""), "{written}");
    // The login the file already holds is no change of it.
    let other = r#"printf '\n[hub]\nmax_runs = 6\n' >> "$1""#;
    let agents = edit(other, session)?;
    assert_eq!(agents.code(), Some(0), "{}", agents.stdout());
    let removed = r#"sed '/^auth = /d' "$1" > "$1.new" && mv "$1.new" "$1""#;
    assert_operators_alone(&edit(removed, session)?, "CLAUDECODE")?;
    let written = fs::read_to_string(&user_file)?;
    assert!(
        written.contains("auth = \"subscription\"") && written.contains("max_runs = 6"),
        "{written}"
    );
    Ok(())
}

#[test]
fn config_verbs_edit_saved_unchanged_after_a_finding_is_abandoned_with_exit_2() -> TestResult {
    let home = tempfile::tempdir()?;
    let dir = tempfile::tempdir()?;
    let editor = editor(
        dir.path(),
        r#"grep -q nope "$1" || printf '\n[hub]\nnope = 1\n' >> "$1""#,
    )?;
    let env = [("VISUAL", editor.into_os_string())];

    let edit = eawf(
        dir.path(),
        home.path(),
        &["config", "edit", "--user", "--json"],
        &env,
    )?;

    assert_eq!(edit.code(), Some(2), "{}", edit.stderr());
    let error = &edit.json()?["errors"][0];
    assert!(
        error["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("edit abandoned: ")),
        "{error}"
    );
    assert!(!home.path().join("config").join("config.toml").exists());
    Ok(())
}

#[test]
fn config_verbs_status_refuses_a_value_in_a_layer_its_scope_excludes() -> TestResult {
    let home = tempfile::tempdir()?;
    let user_scoped = tempfile::tempdir()?;
    let in_repository = managed(
        user_scoped.path(),
        "ABC",
        "\n[accounts.claude]\nauth = \"subscription\"\n",
    )?;
    let local_scoped = tempfile::tempdir()?;
    let in_local = managed(local_scoped.path(), "ABC", "")?;
    fs::create_dir_all(in_local.main_root.join(Repo::LOCAL_DIR_REL))?;
    fs::write(
        in_local.main_root.join(Repo::LOCAL_CONFIG_REL),
        "schema_version = \"2.0\"\n\n[local]\nscratch_root = \"/scratch\"\n",
    )?;

    for (repo, key) in [
        (&in_repository, "accounts.claude.auth"),
        (&in_local, "local.scratch_root"),
    ] {
        let status = eawf(&repo.main_root, home.path(), &["status", "--json"], &[])?;

        assert_eq!(status.code(), Some(2), "{key}: {}", status.stderr());
        let error = &status.json()?["errors"][0];
        assert_eq!(error["code"], "config_layer_refused", "{key}: {error}");
    }
    Ok(())
}

#[test]
fn supervised_status_eawf_status_answers_with_the_hub_stopped_beforehand() -> TestResult {
    let supervisor = Supervisor::start()?;
    let home = supervisor.home();
    let parent = tempfile::tempdir()?;
    let repo = managed(parent.path(), "ABC", "")?;
    register(home, &repo, "ABC")?;
    assert_eq!(
        supervisor.hub_pid(),
        None,
        "the hub runs before the first connection"
    );

    let run = eawf(&repo.main_root, home.path(), &["status", "--json"], &[])?;

    assert_eq!(run.code(), Some(0), "{}", run.stderr());
    assert_eq!(run.json()?["status"], "ok");
    let pid = supervisor
        .hub_pid()
        .ok_or("the supervisor started no hub")?;
    assert_eq!(parent_of(pid)?, std::process::id());
    Ok(())
}
