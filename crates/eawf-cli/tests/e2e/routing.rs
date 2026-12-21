//! Routing to the owning instance's binary, run against the built `eawf`
//! and `eawf-hook`: the hand-over with the owner's instance flag first,
//! `-w` choosing the repository, a routed process that never routes again,
//! a missing owner and an unreadable `owner.json`. Every run gets its own
//! home and hub home with a cleared environment, so no test touches the
//! user's hub or `~/.eawf`.
#![cfg(unix)]

use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use eawf_layout::{Class, Endpoint, Instance, Repo, RuntimeFile, RuntimeKind, System, User};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

/// The command line under test.
const EAWF: &str = env!("CARGO_BIN_EXE_eawf");

/// The instance every client here runs as.
const CLIENT: &str = "dev";

/// The version an owner's install record names.
const OWNER_VERSION: &str = "9.9.9-test";

// ------------------------------------------------------------- fixture

/// A folder removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "eawf-routing-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir(&dir)?;
        Ok(Self(fs::canonicalize(dir)?))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A home, the client's hub home and a work folder for repositories and
/// owner installs.
struct Fixture {
    scratch: Scratch,
    home: PathBuf,
    client_home: PathBuf,
}

impl Fixture {
    fn new() -> io::Result<Self> {
        let scratch = Scratch::new()?;
        let home = scratch.0.join("home");
        let client_home = scratch.0.join("client-home");
        fs::create_dir(&home)?;
        fs::create_dir(&client_home)?;
        Ok(Self {
            scratch,
            home,
            client_home,
        })
    }

    fn path(&self, name: &str) -> PathBuf {
        self.scratch.0.join(name)
    }

    /// A managed git repository `name` of project `code`.
    fn managed(&self, name: &str, code: &str) -> Result<PathBuf, Box<dyn Error>> {
        managed_at(&self.path(name), code)
    }

    /// A hub home for `instance` whose install record names `bin_dir`.
    fn install(&self, instance: &str, bin_dir: &Path) -> io::Result<PathBuf> {
        let hub_home = self.path(&format!("{instance}-home"));
        fs::create_dir_all(&hub_home)?;
        let record = json!({
            "instance": instance,
            "version": OWNER_VERSION,
            "bin_dir": bin_dir,
            "store_format": { "read_min": 2, "write": 2 },
            "protocol": 1,
            "installed_at": "2026-01-01T00:00:00Z",
        });
        fs::write(hub_home.join("instance.json"), record.to_string())?;
        Ok(hub_home)
    }

    /// A folder holding a fake `name` binary that records its arguments,
    /// its `EAWF_ROUTED` and its standard input beside itself, then exits
    /// with `status`.
    fn fake_bin(&self, folder: &str, name: &str, status: u8) -> io::Result<PathBuf> {
        let bin = self.path(folder);
        fs::create_dir_all(&bin)?;
        let fake = bin.join(name);
        fs::write(
            &fake,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$0.args\"\nprintf '%s' \"$EAWF_ROUTED\" > \"$0.routed\"\ncat > \"$0.stdin\"\nexit {status}\n"
            ),
        )?;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755))?;
        Ok(bin)
    }

    /// The `eawf` command in `cwd` with a cleared environment holding only
    /// `PATH`, `HOME`, the client's hub home and instance, and git switched
    /// off from the user's configuration.
    fn eawf(&self, cwd: &Path) -> Command {
        let mut command = eawf_layout::process::command(EAWF);
        self.isolate(&mut command, cwd);
        command
    }

    fn isolate(&self, command: &mut Command, cwd: &Path) {
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &self.home)
            .env("EAWF_HOME", &self.client_home)
            .env("EAWF_INSTANCE", CLIENT)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .current_dir(cwd)
            .stdin(Stdio::null());
    }

    /// Runs `eawf-hook Stop` in `cwd` with a payload of `session`.
    fn hook(&self, cwd: &Path, session: &str) -> Result<Output, Box<dyn Error>> {
        let mut command = eawf_layout::process::command(hook_binary()?);
        self.isolate(&mut command, cwd);
        let mut child = command
            .arg("Stop")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload(cwd, session).as_bytes())?;
        }
        Ok(child.wait_with_output()?)
    }
}

fn repo(dir: &Path) -> Repo {
    Repo {
        main_root: dir.to_path_buf(),
        class: Class::Managed,
    }
}

fn payload(cwd: &Path, session: &str) -> String {
    json!({ "cwd": cwd, "session_id": session, "hook_event_name": "Stop" }).to_string()
}

/// Writes the `owner.json` of the repository at `dir`, naming `instance`
/// with its hub home `hub_home`.
fn own(dir: &Path, instance: &str, hub_home: &Path) -> Result<(), Box<dyn Error>> {
    let record = json!({
        "instance": instance,
        "hub_home": hub_home,
        "version": OWNER_VERSION,
        "store_format": 2,
        "claimed_at": "2026-01-01T00:00:00Z",
    });
    fs::write(
        repo(dir).runtime_file(RuntimeFile::Owner)?,
        record.to_string(),
    )?;
    Ok(())
}

/// Builds `eawf-hook` once per process with the Cargo running the tests,
/// in the same target folder, and returns its path.
fn hook_binary() -> Result<PathBuf, Box<dyn Error>> {
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    BUILT
        .get_or_init(|| {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
            let output = eawf_layout::process::command(&cargo)
                .args([
                    "build",
                    "--locked",
                    "-p",
                    "eawf-hook",
                    "--bin",
                    "eawf-hook",
                    "--message-format=json",
                ])
                .current_dir(env!("CARGO_MANIFEST_DIR"))
                .stdin(Stdio::null())
                .stderr(Stdio::inherit())
                .output()
                .map_err(|error| error.to_string())?;
            if !output.status.success() {
                return Err(format!("building eawf-hook exited with {}", output.status));
            }
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .filter(|message| {
                    message["reason"] == "compiler-artifact"
                        && message["target"]["name"] == "eawf-hook"
                })
                .find_map(|message| message["executable"].as_str().map(PathBuf::from))
                .ok_or_else(|| "cargo built no eawf-hook executable".to_owned())
        })
        .clone()
        .map_err(Into::into)
}

/// The rows of the hook health log of the repository at `dir` whose code
/// is `owner_instance_missing`.
fn owner_missing_rows(dir: &Path) -> Result<Vec<Value>, Box<dyn Error>> {
    let log = repo(dir).runtime(RuntimeKind::Hooks)?.join("health.jsonl");
    let text = match fs::read_to_string(log) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    Ok(text
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|row| row["code"] == "owner_instance_missing")
        .collect())
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// The refusal envelope a `--json` run printed on stdout.
fn envelope(output: &Output) -> Result<Value, Box<dyn Error>> {
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("stdout is not JSON ({error}): {}", text(&output.stdout)).into())
}

// ------------------------------------------------------- the criteria

#[test]
fn routing_rules_hand_over_runs_the_owners_binary_with_its_instance_first() -> TestResult {
    let fixture = Fixture::new()?;
    let main = fixture.managed("main", "ABC")?;
    let bin = fixture.fake_bin("default-bin", "eawf", 7)?;
    let default_home = fixture.install("default", &bin)?;
    own(&main, "default", &default_home)?;

    let output = fixture
        .eawf(&main)
        .args(["--instance", CLIENT, "status", "--json"])
        .output()?;
    assert_eq!(output.status.code(), Some(7), "the owner's status is kept");
    assert_eq!(
        fs::read_to_string(bin.join("eawf.args"))?,
        "--instance\ndefault\nstatus\n--json\n",
        "the owner's flag first, the client's own flag dropped"
    );
    assert_eq!(fs::read_to_string(bin.join("eawf.routed"))?, CLIENT);
    assert_eq!(
        text(&output.stderr),
        format!("eawf: ABC is owned by instance default; using its eawf {OWNER_VERSION}\n")
    );

    let quiet = fixture.eawf(&main).args(["--quiet", "status"]).output()?;
    assert_eq!(quiet.status.code(), Some(7));
    assert_eq!(text(&quiet.stderr), "", "--quiet drops the notice");
    Ok(())
}

#[test]
fn routing_rules_w_selects_the_checkouts_owner_not_the_cwds() -> TestResult {
    let fixture = Fixture::new()?;
    let here = fixture.managed("here", "ABC")?;
    let there = fixture.managed("there", "DEF")?;
    own(&there, "ghost", &fixture.path("ghost-home"))?;

    let from_w = fixture
        .eawf(&here)
        .args(["--json", "-w", "../there", "status"])
        .output()?;
    assert_eq!(from_w.status.code(), Some(4), "{}", text(&from_w.stdout));
    let refusal = envelope(&from_w)?;
    assert_eq!(refusal["errors"][0]["code"], "owner_instance_missing");
    let message = refusal["errors"][0]["message"].as_str().unwrap_or_default();
    assert_eq!(
        message,
        "DEF is owned by instance ghost, which is not installed"
    );
    let remediation = refusal["errors"][0]["remediation"]
        .as_str()
        .unwrap_or_default();
    assert_eq!(
        remediation,
        format!("reinstall it or run eawf repo handover DEF --to {CLIENT} --force-orphan")
    );

    let from_cwd = fixture.eawf(&here).args(["--json", "status"]).output()?;
    assert!(
        !text(&from_cwd.stdout).contains("owner_instance_missing"),
        "the cwd's repository has no owner: {}",
        text(&from_cwd.stdout)
    );
    let text_mode = fixture
        .eawf(&here)
        .args(["-w", "../there", "status"])
        .output()?;
    assert_eq!(text_mode.status.code(), Some(4));
    assert_eq!(
        text(&text_mode.stderr),
        format!(
            "error: DEF is owned by instance ghost, which is not installed\n\
             hint: reinstall it or run eawf repo handover DEF --to {CLIENT} --force-orphan\n\
             exit_code: 4 (DAEMON_UNREACHABLE)\n"
        )
    );
    Ok(())
}

#[test]
fn routing_rules_a_routed_process_never_routes_again() -> TestResult {
    let fixture = Fixture::new()?;
    let owned = fixture.managed("owned", "ABC")?;
    let bin = fixture.fake_bin("default-bin", "eawf", 7)?;
    own(&owned, "default", &fixture.install("default", &bin)?)?;
    let orphan = fixture.managed("orphan", "DEF")?;
    own(&orphan, "ghost", &fixture.path("ghost-home"))?;

    for dir in [&owned, &orphan] {
        let output = fixture
            .eawf(dir)
            .env("EAWF_ROUTED", "default")
            .args(["--json", "status"])
            .output()?;
        assert!(
            !text(&output.stdout).contains("owner_instance_missing"),
            "{}",
            text(&output.stdout)
        );
        assert!(
            !text(&output.stderr).contains("is owned by instance"),
            "{}",
            text(&output.stderr)
        );
    }
    assert!(
        !bin.join("eawf.args").exists(),
        "the owner's binary never ran"
    );
    Ok(())
}

#[test]
fn routing_rules_an_owner_without_its_binary_is_missing() -> TestResult {
    let fixture = Fixture::new()?;
    let main = fixture.managed("main", "ABC")?;
    let empty_bin = fixture.path("empty-bin");
    fs::create_dir(&empty_bin)?;
    own(&main, "default", &fixture.install("default", &empty_bin)?)?;

    let output = fixture.eawf(&main).args(["--json", "status"]).output()?;
    assert_eq!(output.status.code(), Some(4));
    assert_eq!(
        envelope(&output)?["errors"][0]["code"],
        "owner_instance_missing"
    );
    Ok(())
}

#[test]
fn routing_rules_a_garbled_owner_json_makes_status_exit_4() -> TestResult {
    let fixture = Fixture::new()?;
    let main = fixture.managed("main", "ABC")?;
    fs::write(repo(&main).runtime_file(RuntimeFile::Owner)?, "{")?;

    let json = fixture.eawf(&main).args(["status", "--json"]).output()?;
    assert_eq!(json.status.code(), Some(4));
    let refusal = envelope(&json)?;
    assert_eq!(refusal["errors"][0]["code"], "owner_instance_missing");
    let message = refusal["errors"][0]["message"].as_str().unwrap_or_default();
    assert!(message.contains("owner.json unreadable"), "{message}");

    let plain = fixture.eawf(&main).arg("status").output()?;
    assert_eq!(plain.status.code(), Some(4));
    assert!(
        text(&plain.stderr).contains("owner.json unreadable"),
        "{}",
        text(&plain.stderr)
    );
    Ok(())
}

#[test]
fn routing_rules_a_hook_records_a_missing_owner_once_per_session() -> TestResult {
    let fixture = Fixture::new()?;
    let main = fixture.managed("main", "ABC")?;
    own(&main, "ghost", &fixture.path("ghost-home"))?;

    for session in ["s1", "s1", "s2"] {
        let output = fixture.hook(&main, session)?;
        assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
        assert_eq!(text(&output.stdout), "");
    }
    let rows = owner_missing_rows(&main)?;
    let sessions: Vec<&str> = rows
        .iter()
        .filter_map(|row| row["session_id"].as_str())
        .collect();
    assert_eq!(sessions, ["s1", "s2"], "{rows:?}");
    Ok(())
}

#[test]
fn routing_rules_a_hook_hands_the_payload_to_the_owners_hook() -> TestResult {
    let fixture = Fixture::new()?;
    let main = fixture.managed("main", "ABC")?;
    let bin = fixture.fake_bin("default-bin", "eawf-hook", 2)?;
    own(&main, "default", &fixture.install("default", &bin)?)?;

    let output = fixture.hook(&main, "s1")?;
    // The owner's hook exits 2, which would block the host; the routed hook
    // never blocks it by its exit.
    assert_eq!(
        output.status.code(),
        Some(0),
        "the owner's status is dropped"
    );
    assert_eq!(text(&output.stderr), "", "a hook prints nothing on routing");
    assert_eq!(
        fs::read_to_string(bin.join("eawf-hook.args"))?,
        "--instance\ndefault\nStop\n"
    );
    assert_eq!(fs::read_to_string(bin.join("eawf-hook.routed"))?, CLIENT);
    assert_eq!(
        fs::read_to_string(bin.join("eawf-hook.stdin"))?,
        payload(&main, "s1")
    );
    assert!(owner_missing_rows(&main)?.is_empty());
    Ok(())
}

// ------------------------------------------- two instances side by side

/// The instances of the two-hub tests, both throwaway Rust test instances
/// under the test home.
const INSTANCES: [&str; 2] = ["default", "dev"];

/// A mutation of the two-hub tests: create one Track.
const CREATE_TRACK: [&str; 8] = [
    "--json",
    "track",
    "create",
    "TRK-ISO",
    "--name",
    "isolation",
    "--actor",
    "operator:OP-0001",
];

/// How long a hub may take to answer ping ready.
const READY_WAIT: Duration = Duration::from_secs(10);

/// A throwaway home whose four per-instance user roots are set, with the
/// `default` and `dev` hubs running in it, each installed with a binary
/// folder holding the `eawf` under test. A planted 0.7.4 home folder lies
/// in it.
struct TwoHubs {
    root: Scratch,
    hubs: Vec<(String, Child)>,
}

impl TwoHubs {
    fn start() -> Result<Self, Box<dyn Error>> {
        let root = short_scratch()?;
        let mut two = Self {
            root,
            hubs: Vec::new(),
        };
        for folder in ["home", "config", "state", "cache", "run"] {
            fs::create_dir(two.path(folder))?;
        }
        fs::set_permissions(two.path("run"), fs::Permissions::from_mode(0o700))?;
        let legacy = two.path("home").join(".eawf");
        fs::create_dir_all(legacy.join("instances"))?;
        fs::write(legacy.join("config.yaml"), "hub: legacy\n")?;
        fs::write(legacy.join("instances").join("x.json"), "{\"x\": 1}\n")?;
        let eawfd = eawf_testkit::binary::eawfd()?;
        for instance in INSTANCES {
            let bin = two.path(&format!("bin-{instance}"));
            fs::create_dir(&bin)?;
            std::os::unix::fs::symlink(EAWF, bin.join("eawf"))?;
            let hub_home = two.hub_home(instance)?;
            fs::create_dir_all(&hub_home)?;
            let record = json!({
                "instance": instance,
                "version": env!("CARGO_PKG_VERSION"),
                "bin_dir": bin,
                "store_format": { "read_min": 2, "write": 2 },
                "protocol": 1,
                "installed_at": "2026-01-01T00:00:00Z",
            });
            fs::write(hub_home.join("instance.json"), record.to_string())?;
            let mut command = eawf_layout::process::command(&eawfd);
            two.roots(&mut command);
            let child = command
                .args(["--instance", instance, "hub", "run", "--foreground"])
                .current_dir(two.path("home"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()?;
            two.hubs.push((instance.to_owned(), child));
            two.wait_ready(instance)?;
        }
        Ok(two)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.root.0.join(name)
    }

    /// The user eawf-layout sees on this host for the roots
    /// [`TwoHubs::roots`] sets.
    fn user(&self) -> User {
        User {
            system: System::host(),
            env: [
                ("XDG_CONFIG_HOME", self.path("config")),
                ("XDG_STATE_HOME", self.path("state")),
                ("XDG_CACHE_HOME", self.path("cache")),
                ("XDG_RUNTIME_DIR", self.path("run")),
            ]
            .into_iter()
            .collect(),
            home: self.path("home"),
        }
    }

    /// The hub home of `instance` as eawf-layout places it on this host:
    /// under the state folder on Linux, under the home on macOS.
    fn hub_home(&self, instance: &str) -> Result<PathBuf, Box<dyn Error>> {
        Ok(self.user().roots(&Instance::parse(instance)?).hub_home)
    }

    /// The socket of `instance` as eawf-layout places it on this host for
    /// the roots [`TwoHubs::roots`] sets: under the runtime folder on
    /// Linux, under the home on macOS.
    fn socket(&self, instance: &str) -> Result<PathBuf, Box<dyn Error>> {
        match self.user().roots(&Instance::parse(instance)?).endpoint {
            Endpoint::Socket(path) => Ok(path),
            Endpoint::Pipe(_) => Err(format!("the {instance} hub listens on a pipe").into()),
        }
    }

    fn pid(&self, instance: &str) -> Option<u32> {
        self.hubs
            .iter()
            .find(|(name, _)| name == instance)
            .map(|(_, child)| child.id())
    }

    /// A cleared environment holding `PATH`, the home, the four user roots
    /// and git switched off from the user's configuration.
    fn roots(&self, command: &mut Command) {
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path("home"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_STATE_HOME", self.path("state"))
            .env("XDG_CACHE_HOME", self.path("cache"))
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }

    fn wait_ready(&self, instance: &str) -> Result<(), Box<dyn Error>> {
        let socket = self.socket(instance)?;
        let deadline = Instant::now() + READY_WAIT;
        while Instant::now() < deadline {
            if let Ok(mut client) = eawf_testkit::Client::connect(&socket)
                && let Ok(answer) = client.call("daemon.ping", &json!({}))
                && answer["result"]["state"] == "ready"
            {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err(format!("the {instance} hub did not answer ready").into())
    }

    /// A managed git repository `name` of project `code`, added to the
    /// registry of `owner`, which claims it.
    fn repo(&self, name: &str, code: &str, owner: &str) -> Result<PathBuf, Box<dyn Error>> {
        let dir = managed_at(&self.path(name), code)?;
        let mut client = eawf_testkit::Client::connect(&self.socket(owner)?)?;
        let added = client.call(
            "repo.add",
            &json!({ "idempotency_key": format!("add-{code}"), "path": dir }),
        )?;
        if added.get("result").is_none() {
            return Err(format!("repo.add {code}: {added}").into());
        }
        Ok(dir)
    }

    /// `eawf status --json` in `cwd` as `instance`.
    fn status(&self, cwd: &Path, instance: &str) -> Command {
        self.eawf(cwd, instance, &["status", "--json"])
    }

    /// `eawf <args>` in `cwd` as `instance`.
    fn eawf(&self, cwd: &Path, instance: &str, args: &[&str]) -> Command {
        let mut command = eawf_layout::process::command(EAWF);
        self.roots(&mut command);
        command
            .env("EAWF_INSTANCE", instance)
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::null());
        command
    }

    /// Every file below the planted 0.7.4 home folder with its bytes.
    fn legacy_snapshot(&self) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
        let mut files = Vec::new();
        let mut pending = vec![self.path("home").join(".eawf")];
        while let Some(dir) = pending.pop() {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    files.push((path.clone(), fs::read(path)?));
                }
            }
        }
        files.sort();
        Ok(files)
    }
}

impl Drop for TwoHubs {
    fn drop(&mut self) {
        for (_, child) in &mut self.hubs {
            // The hub may have exited already; either way it is gone once
            // wait returns.
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A scratch folder short enough for the socket paths below it.
fn short_scratch() -> io::Result<Scratch> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = PathBuf::from("/tmp").join(format!(
        "eawf-iso-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir(&dir)?;
    Ok(Scratch(fs::canonicalize(dir)?))
}

/// Makes `dir` a managed git repository of project `code`.
fn managed_at(dir: &Path, code: &str) -> Result<PathBuf, Box<dyn Error>> {
    fs::create_dir(dir)?;
    let status = eawf_layout::process::command("git")
        .args(["init", "--quiet"])
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdout(Stdio::null())
        .status()?;
    if !status.success() {
        return Err(format!("git init exited {status}").into());
    }
    let repo = repo(dir);
    if let Some(folder) = repo.decisions().parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(repo.decisions(), "")?;
    fs::write(
        repo.config(),
        format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{code}\"\n"),
    )?;
    Ok(dir.to_path_buf())
}

/// The pid of the hub whose `daemon.status` answer a `--json` run
/// printed.
fn answered_by(output: &Output) -> Result<Option<u64>, Box<dyn Error>> {
    let answer = envelope(output)?;
    Ok(answer["result"]["pid"].as_u64())
}

#[test]
fn instance_isolation_holds_through_routing_between_default_and_dev() -> TestResult {
    let two = TwoHubs::start()?;
    let before = two.legacy_snapshot()?;
    let abc = two.repo("abc", "ABC", "default")?;
    let def = two.repo("def", "DEF", "dev")?;
    let default_pid = two.pid("default").map(u64::from);
    let dev_pid = two.pid("dev").map(u64::from);

    for (dir, owner_pid) in [(&abc, default_pid), (&def, dev_pid)] {
        for client in INSTANCES {
            let output = two.status(dir, client).output()?;
            assert_eq!(
                output.status.code(),
                Some(0),
                "{client} in {}: {}{}",
                dir.display(),
                text(&output.stdout),
                text(&output.stderr)
            );
            assert_eq!(
                answered_by(&output)?,
                owner_pid,
                "{client} in {}",
                dir.display()
            );
        }
    }

    let inherited = two.status(&abc, "dev").output()?;
    assert_eq!(
        text(&inherited.stderr),
        format!(
            "eawf: ABC is owned by instance default; using its eawf {}\n",
            env!("CARGO_PKG_VERSION")
        ),
        "EAWF_INSTANCE=dev in a default-owned repository prints the routing line"
    );
    assert_eq!(answered_by(&inherited)?, default_pid);

    let forced = two
        .eawf(&abc, "dev", &CREATE_TRACK)
        .env("EAWF_ROUTED", "default")
        .output()?;
    assert_eq!(forced.status.code(), Some(3), "{}", text(&forced.stdout));
    assert_eq!(
        envelope(&forced)?["errors"][0]["code"],
        "repo_owned_by_instance"
    );
    assert!(!text(&forced.stderr).contains("is owned by instance"));
    let routed = two.eawf(&abc, "dev", &CREATE_TRACK).output()?;
    assert_eq!(
        routed.status.code(),
        Some(0),
        "the same mutation routed to the owner: {}{}",
        text(&routed.stdout),
        text(&routed.stderr)
    );
    let status_forced = two
        .status(&abc, "dev")
        .env("EAWF_ROUTED", "default")
        .output()?;
    assert_eq!(status_forced.status.code(), Some(3));

    assert_eq!(
        two.legacy_snapshot()?,
        before,
        "the 0.7.4 home is untouched"
    );
    Ok(())
}

#[test]
fn state_path_environment_is_ignored_by_status_and_the_hook() -> TestResult {
    let two = TwoHubs::start()?;
    let abc = two.repo("abc", "ABC", "dev")?;
    let other = managed_at(&two.path("other"), "OTH")?;
    own(&other, "ghost", &two.path("ghost-home"))?;
    let other_state = repo(&other).decisions();
    let other_state = other_state.parent().unwrap_or(&other);

    let output = two
        .status(&abc, "dev")
        .env("EA_STATE", other_state)
        .env("EAWF_STATE", &other)
        .output()?;
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}{}",
        text(&output.stdout),
        text(&output.stderr)
    );
    assert_eq!(answered_by(&output)?, two.pid("dev").map(u64::from));

    let mut hook = eawf_layout::process::command(hook_binary()?);
    two.roots(&mut hook);
    let mut child = hook
        .env("EAWF_INSTANCE", "dev")
        .env("EA_STATE", other_state)
        .env("EAWF_STATE", &other)
        .arg("Stop")
        .current_dir(&abc)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload(&abc, "s1").as_bytes())?;
    }
    let hooked = child.wait_with_output()?;
    assert_eq!(hooked.status.code(), Some(0), "{}", text(&hooked.stderr));
    assert_eq!(text(&hooked.stderr), "", "the cwd's repository is served");
    assert!(
        owner_missing_rows(&other)?.is_empty(),
        "the other tree is never resolved"
    );
    Ok(())
}
