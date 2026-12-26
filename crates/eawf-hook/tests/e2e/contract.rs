//! The hook contract, run against the built `eawf-hook` binary: the
//! stand-downs outside a managed repository and in a 0.7 tree, the health
//! rows of a stopped hub, hook events against a cold hub that the test
//! kit's socket-activation supervisor starts, the message catalogue and
//! the start-up figures. Every run gets its own home, hub home and work
//! folder, so no test touches the user's hub, `~/.eawf` or `~/.claude`.
//!
//! The cold-hub test runs the `eawfd` of the same target folder; the test
//! kit builds it there first when no run has.
#![cfg(unix)]

#[path = "../../src/catalogue.rs"]
#[allow(dead_code)]
mod catalogue;

use std::collections::BTreeSet;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eawf_testkit::supervisor::Supervisor;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

/// The binary under test.
const HOOK: &str = env!("CARGO_BIN_EXE_eawf-hook");

/// The Claude Code events the plugin registers.
const EVENTS: [&str; 11] = [
    "SessionStart",
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "PermissionRequest",
    "SubagentStart",
    "SubagentStop",
    "Stop",
    "PreCompact",
    "SessionEnd",
];

/// The SessionStart line of a 0.7 tree, verbatim from the hooks spec.
const LEGACY_LINE: &str = "eawf: this repository uses the eawf 0.7 layout; run eawf import";

/// The instance the fixture's hub home records.
const INSTANCE: &str = "test-0000c0de";

/// The project code of the managed fixtures.
const CODE: &str = "ABC";

/// The socket path length, the 104 bytes of macOS `sun_path`, from which
/// eawf-layout moves the hub socket out of the hub home to `/tmp`. A
/// fixture whose socket path reaches it moves its folder to `/tmp`
/// instead, so the endpoint the hook probes stays inside the fixture.
const SOCKET_PATH_LIMIT: usize = 104;

/// The fields of a health row.
const ROW_FIELDS: [&str; 7] = [
    "at",
    "code",
    "detail",
    "error",
    "event",
    "hook",
    "session_id",
];

// ------------------------------------------------------------- fixture

/// A folder removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos());
        let name = format!(
            "eawf-hook-{}-{}-{nanos:x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let create = |root: &Path| -> io::Result<PathBuf> {
            let dir = root.join(&name);
            fs::create_dir(&dir)?;
            fs::canonicalize(dir)
        };
        // The length is measured on the final path: on macOS the
        // canonical form of the temporary folder gains `/private`.
        let mut dir = create(&std::env::temp_dir())?;
        let socket = dir.join("eawf-home/run/hub.sock");
        if socket.as_os_str().len() >= SOCKET_PATH_LIMIT {
            fs::remove_dir(&dir)?;
            dir = create(Path::new("/tmp"))?;
        }
        Ok(Self(dir))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A home, a hub home with its install record, a folder holding a fake
/// `eawfd` that leaves a marker when run, and a work folder for trees.
struct Fixture {
    scratch: Scratch,
    home: PathBuf,
    eawf_home: PathBuf,
    bin: PathBuf,
    work: PathBuf,
}

impl Fixture {
    fn new() -> io::Result<Self> {
        let scratch = Scratch::new()?;
        let [home, eawf_home, bin, work] =
            ["home", "eawf-home", "bin", "work"].map(|name| scratch.0.join(name));
        for dir in [&home, &eawf_home, &bin, &work] {
            fs::create_dir(dir)?;
        }
        let record = json!({ "instance": INSTANCE, "bin_dir": bin });
        fs::write(eawf_home.join("instance.json"), record.to_string())?;
        let fake = bin.join("eawfd");
        let marker = scratch.0.join("eawfd-ran");
        fs::write(&fake, format!("#!/bin/sh\n: > '{}'\n", marker.display()))?;
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755))?;
        Ok(Self {
            scratch,
            home,
            eawf_home,
            bin,
            work,
        })
    }

    fn root(&self) -> &Path {
        &self.scratch.0
    }

    /// Whether anything ran the fake `eawfd`.
    fn eawfd_ran(&self) -> bool {
        self.root().join("eawfd-ran").exists()
    }

    /// `PATH` with the fake `eawfd` first, so a hook that looked one up
    /// would find it.
    fn path_var(&self) -> io::Result<OsString> {
        let mut dirs = vec![self.bin.clone()];
        dirs.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        std::env::join_paths(dirs).map_err(io::Error::other)
    }

    /// The hook command for `event` in `cwd`, with a cleared environment
    /// holding only `PATH`, `HOME` and `EAWF_HOME`, and the coverage
    /// profile when the test runs with one.
    fn command(&self, event: &str, cwd: &Path) -> io::Result<Command> {
        let mut command = Command::new(HOOK);
        command
            .arg(event)
            .env_clear()
            .env("PATH", self.path_var()?)
            .env("HOME", &self.home)
            .env("EAWF_HOME", &self.eawf_home)
            .current_dir(cwd);
        crate::coverage_profile(&mut command)?;
        Ok(command)
    }

    /// Runs the hook for `event` in `cwd` with a payload naming `session`.
    fn hook(&self, event: &str, cwd: &Path, session: &str) -> io::Result<Output> {
        run(self.command(event, cwd)?, &payload(event, session, cwd))
    }

    /// `git init` in a new folder `name` under the work folder.
    fn git_repo(&self, name: &str) -> io::Result<PathBuf> {
        let dir = self.work.join(name);
        fs::create_dir(&dir)?;
        let status = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdout(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!("git init exited {status}")));
        }
        Ok(dir)
    }

    /// A managed repository `name` of project `code` whose config holds
    /// `schema_version`, registered with the fixture's hub when
    /// `registered`.
    fn managed(&self, name: &str, schema_version: &str, registered: bool) -> io::Result<PathBuf> {
        let dir = self.git_repo(name)?;
        fs::create_dir_all(dir.join(".ea/state"))?;
        fs::write(dir.join(".ea/state/decisions.jsonl"), "")?;
        fs::write(
            dir.join(".ea/config.toml"),
            format!("schema_version = \"{schema_version}\"\n\n[project]\ncode = \"{CODE}\"\n"),
        )?;
        if registered {
            register(&self.eawf_home, &dir)?;
        }
        Ok(dir)
    }

    /// A 0.7 tree `name`.
    fn legacy07(&self, name: &str) -> io::Result<PathBuf> {
        let dir = self.git_repo(name)?;
        fs::create_dir_all(dir.join(".ea/generations"))?;
        Ok(dir)
    }
}

/// Writes `registry.json` in `hub_home` with `root` registered as
/// [`CODE`], in the closed model the hub reads.
fn register(hub_home: &Path, root: &Path) -> io::Result<()> {
    let registry = json!({
        "format": 2,
        "repos": {
            CODE: {
                "code": CODE,
                "repo_id": "0123456789abcdef",
                "main_root": root,
                "common_dir": root.join(".git"),
                "workspace": null,
                "registered_at": "2026-01-01T00:00:00Z",
            }
        },
        "workspaces": {},
    });
    fs::write(hub_home.join("registry.json"), registry.to_string())
}

/// A Claude Code payload for `event`.
fn payload(event: &str, session: &str, cwd: &Path) -> Vec<u8> {
    json!({
        "session_id": session,
        "transcript_path": "/nonexistent/transcript.jsonl",
        "cwd": cwd,
        "hook_event_name": event,
    })
    .to_string()
    .into_bytes()
}

/// Runs `command` with `stdin` written to it and returns its output.
fn run(mut command: Command, stdin: &[u8]) -> io::Result<Output> {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut input) = child.stdin.take() {
        // A hook that stands down before reading may close its end first.
        let _ = input.write_all(stdin);
    }
    child.wait_with_output()
}

/// The rows of `repo`'s health log; none when the file is absent.
fn health_rows(repo: &Path) -> io::Result<Vec<Value>> {
    let text = match fs::read_to_string(repo.join(".ea/local/runtime/hooks/health.jsonl")) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    text.lines()
        .map(|line| serde_json::from_str(line).map_err(io::Error::other))
        .collect()
}

/// Every folder and file below `dir`.
fn files_under(dir: &Path) -> io::Result<BTreeSet<PathBuf>> {
    let mut found = BTreeSet::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(folder) = stack.pop() {
        for entry in fs::read_dir(&folder)? {
            let path = entry?.path();
            if path.is_dir() && !path.is_symlink() {
                stack.push(path.clone());
            }
            found.insert(path);
        }
    }
    Ok(found)
}

/// The processes whose environment holds `EAWF_HOME=<home>`: anything a
/// hook started would inherit it.
#[cfg(target_os = "linux")]
fn processes_with_home(home: &Path) -> io::Result<Vec<u32>> {
    let mut needle = b"EAWF_HOME=".to_vec();
    needle.extend_from_slice(home.as_os_str().as_encoded_bytes());
    let mut found = Vec::new();
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok())
        else {
            continue;
        };
        // A process that exits meanwhile, or one of another user, is not ours.
        let Ok(environ) = fs::read(entry.path().join("environ")) else {
            continue;
        };
        if environ.split(|byte| *byte == 0).any(|var| var == needle) {
            found.push(pid);
        }
    }
    Ok(found)
}

/// Asserts that `output` is a silent pass: exit 0, nothing on either
/// stream.
fn assert_silent(output: &Output, what: &str) {
    assert_eq!(output.status.code(), Some(0), "{what}: exit status");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "",
        "{what}: stdout"
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stderr),
        "",
        "{what}: stderr"
    );
}

/// The `additionalContext` of a hook answer for `event`.
fn additional_context(stdout: &[u8], event: &str) -> Result<String, Box<dyn Error>> {
    let answer: Value = serde_json::from_slice(stdout)?;
    let output = &answer["hookSpecificOutput"];
    assert_eq!(output["hookEventName"], event, "answer {answer}");
    let text = output["additionalContext"]
        .as_str()
        .ok_or_else(|| format!("no additionalContext in {answer}"))?;
    Ok(text.to_owned())
}

/// The reason of a PreToolUse deny answer.
fn deny_reason(stdout: &[u8]) -> Result<String, Box<dyn Error>> {
    let answer: Value = serde_json::from_slice(stdout)?;
    let output = &answer["hookSpecificOutput"];
    assert_eq!(output["permissionDecision"], "deny", "answer {answer}");
    let text = output["permissionDecisionReason"]
        .as_str()
        .ok_or_else(|| format!("no permissionDecisionReason in {answer}"))?;
    Ok(text.to_owned())
}

/// The catalogue entry `text` renders, if any.
fn entry_of(text: &str) -> Option<catalogue::Entry> {
    catalogue::ENTRIES
        .into_iter()
        .find(|entry| catalogue::renders(entry, text))
}

// ------------------------------------------------------ CR-1: cold hub

#[test]
fn cold_hub_hook_events_add_no_unreachable_row() -> TestResult {
    let supervisor = Supervisor::start()?;
    let mut fixture = Fixture::new()?;
    fixture.eawf_home = supervisor.home().path().to_path_buf();
    let repo = fixture.managed("main", "2.0", true)?;
    assert_eq!(
        supervisor.hub_pid(),
        None,
        "the hub runs before the first event"
    );
    for n in 0..100 {
        let event = EVENTS[n % EVENTS.len()];
        let output = fixture.hook(event, &repo, "session-1")?;
        assert_eq!(output.status.code(), Some(0), "event {n}, {event}");
        assert_eq!(
            String::from_utf8_lossy(&output.stderr),
            "",
            "event {n}, {event}"
        );
    }
    assert!(supervisor.hub_pid().is_some(), "no event started the hub");
    let rows = health_rows(&repo)?;
    assert!(
        rows.iter().all(|row| row["code"] != "hub_unreachable"),
        "{rows:?}"
    );
    assert_eq!(rows, Vec::<Value>::new());
    Ok(())
}

// ------------------------------------------------- CR-2: hook contract

#[test]
fn hook_contract_starts_no_process_and_records_one_unsupervised_row() -> TestResult {
    let fixture = Fixture::new()?;
    let repo = fixture.managed("main", "2.0", true)?;
    let hub_home_before = files_under(&fixture.eawf_home)?;
    for event in EVENTS {
        for _ in 0..50 {
            let output = fixture.hook(event, &repo, "session-1")?;
            assert_eq!(output.status.code(), Some(0), "{event}");
            assert_eq!(String::from_utf8_lossy(&output.stdout), "", "{event}");
        }
    }
    let rows = health_rows(&repo)?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["code"], "hub_unsupervised");
    assert_eq!(rows[0]["session_id"], "session-1");
    assert!(!fixture.eawfd_ran(), "a hook ran eawfd");
    assert_eq!(files_under(&fixture.eawf_home)?, hub_home_before);
    #[cfg(target_os = "linux")]
    assert_eq!(processes_with_home(&fixture.eawf_home)?, Vec::<u32>::new());
    Ok(())
}

#[test]
fn hook_contract_legacy07_session_start_prints_the_layout_line_once() -> TestResult {
    let fixture = Fixture::new()?;
    let repo = fixture.legacy07("old")?;
    let start = fixture.hook("SessionStart", &repo, "session-1")?;
    assert_eq!(start.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&start.stderr), "");
    let stdout = String::from_utf8(start.stdout.clone())?;
    assert_eq!(stdout.matches(LEGACY_LINE).count(), 1, "{stdout}");
    assert_eq!(
        additional_context(&start.stdout, "SessionStart")?,
        LEGACY_LINE
    );
    let pre_tool = fixture.hook("PreToolUse", &repo, "session-1")?;
    assert_silent(&pre_tool, "PreToolUse");
    assert!(!repo.join(".ea/local").exists());
    Ok(())
}

#[test]
fn hook_contract_stays_silent_and_writes_nothing_outside_managed() -> TestResult {
    let fixture = Fixture::new()?;
    let plain = fixture.work.join("plain");
    fs::create_dir(&plain)?;
    let git_only = fixture.git_repo("git-only")?;
    let legacy06 = fixture.git_repo("legacy06")?;
    fs::create_dir(legacy06.join(".ea"))?;
    fs::write(legacy06.join(".ea/state.json"), "{}")?;
    let before = files_under(fixture.root())?;
    for dir in [&plain, &git_only, &legacy06] {
        for event in EVENTS {
            let output = fixture.hook(event, dir, "session-1")?;
            assert_silent(&output, &format!("{event} in {}", dir.display()));
        }
        let unknown = fixture.hook("NoSuchEvent", dir, "session-1")?;
        assert_silent(&unknown, "an unknown event");
        let garbage = run(fixture.command("PreToolUse", dir)?, b"not json")?;
        assert_silent(&garbage, "a malformed payload");
    }
    assert_eq!(files_under(fixture.root())?, before);
    Ok(())
}

#[test]
fn hook_contract_hooks_off_exits_before_the_probe() -> TestResult {
    let fixture = Fixture::new()?;
    let repo = fixture.managed("main", "2.0", true)?;
    for event in EVENTS {
        let mut command = fixture.command(event, &repo)?;
        command.env("EAWF_HOOKS", "off");
        let output = run(command, &payload(event, "session-1", &repo))?;
        assert_silent(&output, event);
    }
    assert!(!repo.join(".ea/local").exists());
    Ok(())
}

/// Claims `repo` for another installed instance and returns the folder
/// its `eawf-hook` goes in.
fn claim_for_another_instance(fixture: &Fixture, repo: &Path) -> io::Result<PathBuf> {
    const OWNER: &str = "test-0000beef";
    let [owner_home, owner_bin] = ["owner-home", "owner-bin"].map(|name| fixture.root().join(name));
    for dir in [&owner_home, &owner_bin] {
        fs::create_dir(dir)?;
    }
    let record = json!({ "instance": OWNER, "bin_dir": owner_bin, "version": "0.1.0" });
    fs::write(owner_home.join("instance.json"), record.to_string())?;
    let claim = json!({
        "instance": OWNER,
        "hub_home": owner_home,
        "version": "0.1.0",
        "store_format": 2,
        "claimed_at": "2026-01-01T00:00:00Z",
    });
    fs::create_dir_all(repo.join(".ea/local/runtime"))?;
    fs::write(repo.join(".ea/local/runtime/owner.json"), claim.to_string())?;
    Ok(owner_bin)
}

/// Installs an owner's `eawf-hook` in `owner_bin` that reads its input
/// and runs `body`.
fn owner_hook(owner_bin: &Path, body: &str) -> io::Result<()> {
    let fake = owner_bin.join("eawf-hook");
    fs::write(&fake, format!("#!/bin/sh\ncat > /dev/null\n{body}\n"))?;
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755))
}

#[test]
fn hook_contract_exits_zero_whatever_the_owners_hook_exits() -> TestResult {
    let fixture = Fixture::new()?;
    let repo = fixture.managed("main", "2.0", true)?;
    let owner_bin = claim_for_another_instance(&fixture, &repo)?;
    let marker = fixture.root().join("owner-hook-ran");
    // 101 is the status of a Rust panic.
    for status in [101, 2, 1] {
        owner_hook(
            &owner_bin,
            &format!("echo {status} >> '{}'\nexit {status}", marker.display()),
        )?;
        let output = fixture.hook("PreToolUse", &repo, "session-1")?;
        assert_eq!(
            output.status.code(),
            Some(0),
            "the owner's hook exited {status}"
        );
    }
    assert_eq!(fs::read_to_string(&marker)?, "101\n2\n1\n");
    let rows = health_rows(&repo)?;
    assert_eq!(rows.len(), 1, "one row per session: {rows:?}");
    assert_eq!(rows[0]["code"], "owner_hook_failed");
    Ok(())
}

#[test]
fn hook_contract_an_owners_hook_that_panics_leaves_one_row_and_exits_zero() -> TestResult {
    let fixture = Fixture::new()?;
    let repo = fixture.managed("main", "2.0", true)?;
    let owner_bin = claim_for_another_instance(&fixture, &repo)?;
    // A Rust panic writes its message to standard error and exits 101.
    owner_hook(
        &owner_bin,
        "echo \"thread 'main' panicked at src/main.rs:1:1:\" >&2\nexit 101",
    )?;
    for session in ["session-1", "session-1", "session-2"] {
        let output = fixture.hook("PreToolUse", &repo, session)?;
        assert_eq!(output.status.code(), Some(0), "the routing hook's status");
    }
    let rows = health_rows(&repo)?;
    let sessions: Vec<&str> = rows
        .iter()
        .filter_map(|row| row["session_id"].as_str())
        .collect();
    assert_eq!(sessions, ["session-1", "session-2"], "{rows:?}");
    for row in &rows {
        assert_eq!(row["code"], "owner_hook_failed");
        assert_eq!(row["hook"], "route");
    }
    owner_hook(&owner_bin, "exit 0")?;
    fixture.hook("PreToolUse", &repo, "session-3")?;
    assert_eq!(health_rows(&repo)?.len(), 2, "a passing owner's hook");
    Ok(())
}

// ------------------------------------------- CR-3: message catalogue

#[test]
fn message_catalogue_every_output_renders_one_entry() -> TestResult {
    let fixture = Fixture::new()?;
    let legacy = fixture.legacy07("old")?;
    let newer = fixture.managed("newer", "3.0", true)?;
    let unregistered = fixture.git_repo("unregistered")?;
    fs::create_dir_all(unregistered.join(".ea/state"))?;
    fs::write(
        unregistered.join(".ea/config.toml"),
        "schema_version = \"2.0\"\n[project]\ncode = \"XYZ\"\n",
    )?;
    let stopped = fixture.managed("main", "2.0", true)?;
    let plain = fixture.work.join("plain");
    fs::create_dir(&plain)?;

    let mut seen = BTreeSet::new();
    let mut check = |output: &Output, event: &str| -> TestResult {
        assert_eq!(output.status.code(), Some(0), "{event}");
        if !output.stdout.is_empty() {
            let text = additional_context(&output.stdout, event)?;
            let entry = entry_of(&text).ok_or_else(|| format!("stdout {text:?}"))?;
            seen.insert(entry.message_id);
        }
        let stderr = String::from_utf8(output.stderr.clone())?;
        assert!(stderr.is_empty() || stderr.ends_with('\n'), "{stderr:?}");
        for line in stderr.lines() {
            let entry = entry_of(line).ok_or_else(|| format!("stderr {line:?}"))?;
            seen.insert(entry.message_id);
        }
        Ok(())
    };
    for (n, dir) in [&legacy, &newer, &unregistered, &stopped, &plain]
        .into_iter()
        .enumerate()
    {
        for event in EVENTS.into_iter().chain(["NoSuchEvent"]) {
            check(&fixture.hook(event, dir, &format!("session-{n}"))?, event)?;
        }
        check(
            &run(fixture.command("PreToolUse", dir)?, b"")?,
            "PreToolUse",
        )?;
        check(
            &run(fixture.command("PreToolUse", dir)?, b"[1, 2]")?,
            "PreToolUse",
        )?;
    }
    let mut legacy_run = fixture.command("legacy-run", &stopped)?;
    legacy_run.arg("session_start");
    let session_start = payload("SessionStart", "session-legacy", &stopped);
    check(&run(legacy_run, &session_start)?, "SessionStart")?;
    let push = json!({
        "session_id": "session-guard",
        "cwd": stopped,
        "hook_event_name": "PreToolUse",
        "tool_name": "Bash",
        "tool_input": { "command": "git push --force" },
    });
    let denied = run(
        fixture.command("PreToolUse", &stopped)?,
        push.to_string().as_bytes(),
    )?;
    assert_eq!(denied.status.code(), Some(0), "guard deny");
    let reason = deny_reason(&denied.stdout)?;
    let entry = entry_of(&reason).ok_or_else(|| format!("deny reason {reason:?}"))?;
    seen.insert(entry.message_id);
    let every: BTreeSet<_> = catalogue::ENTRIES
        .iter()
        .map(|entry| entry.message_id)
        .collect();
    assert_eq!(seen, every, "every entry is reached by a fixture path");

    let start = fixture.hook("SessionStart", &unregistered, "session-x")?;
    assert_eq!(
        additional_context(&start.stdout, "SessionStart")?,
        "eawf: XYZ is not registered on this machine; ask me to register it"
    );
    Ok(())
}

#[test]
fn message_catalogue_infrastructure_error_is_one_row_one_line_exit_zero() -> TestResult {
    let fixture = Fixture::new()?;
    let repo = fixture.managed("main", "2.0", true)?;

    let stopped = fixture.hook("PreToolUse", &repo, "session-1")?;
    assert_eq!(stopped.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&stopped.stdout), "");
    let line = String::from_utf8(stopped.stderr)?;
    assert_eq!(line.lines().count(), 1, "{line:?}");
    assert_eq!(
        entry_of(line.trim_end()).map(|entry| entry.message_id),
        Some("hook_failed")
    );
    let rows = health_rows(&repo)?;
    assert_eq!(rows.len(), 1, "{rows:?}");
    let fields: Vec<&str> = rows[0]
        .as_object()
        .map(|row| row.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(fields, ROW_FIELDS);
    assert_eq!(rows[0]["event"], "PreToolUse");
    assert_eq!(rows[0]["code"], "hub_unsupervised");

    let garbage = run(fixture.command("PostToolUse", &repo)?, b"{\"cwd\": ")?;
    assert_eq!(garbage.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&garbage.stdout), "");
    assert_eq!(String::from_utf8(garbage.stderr)?.lines().count(), 1);
    let rows = health_rows(&repo)?;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[1]["code"], "payload_invalid");
    assert_eq!(rows[1]["session_id"], Value::Null);
    Ok(())
}

/// The hook's source files other than the catalogue that write to
/// standard output or standard error, as `file:line` lines.
fn stdio_writers(src: &Path) -> io::Result<Vec<String>> {
    // Built from parts so this file does not hold the needles it scans for.
    let needles = [
        ["print", "!"].concat(),
        ["println", "!"].concat(),
        ["stdout", "()"].concat(),
        ["stderr", "()"].concat(),
        ["dbg", "!"].concat(),
    ];
    let mut found = Vec::new();
    let mut files: Vec<PathBuf> = files_under(src)?
        .into_iter()
        .filter(|path| path.extension().is_some_and(|ext| ext == "rs"))
        .collect();
    files.sort();
    for file in files {
        if file.file_name().is_some_and(|name| name == "catalogue.rs") {
            continue;
        }
        let text = fs::read_to_string(&file)?;
        for (n, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            if needles.iter().any(|needle| code.contains(needle.as_str())) {
                found.push(format!("{}:{}", file.display(), n + 1));
            }
        }
    }
    Ok(found)
}

#[test]
fn message_catalogue_source_writes_stdio_only_in_the_catalogue() -> TestResult {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    assert_eq!(stdio_writers(&src)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn message_catalogue_source_scan_flags_a_print_outside_the_catalogue() -> TestResult {
    let scratch = Scratch::new()?;
    let planted = ["e", "println!(\"eawf: hook failed\");"].concat();
    fs::write(
        scratch.0.join("main.rs"),
        format!("fn main() {{\n    {planted}\n}}\n"),
    )?;
    fs::write(scratch.0.join("catalogue.rs"), format!("{planted}\n"))?;
    let found = stdio_writers(&scratch.0)?;
    assert_eq!(
        found,
        [format!("{}:2", scratch.0.join("main.rs").display())]
    );
    Ok(())
}

// ----------------------------------------------- CR-4: hook start-up

/// The start-up figures of one command: the warm minimum of 7 samples
/// taken after one discarded warm-up, and the 95th and 99th percentiles
/// over 100 further runs.
#[derive(Debug, PartialEq, Eq)]
struct Figures {
    warm_minimum: Duration,
    p95: Duration,
    p99: Duration,
}

/// The samples of the warm minimum.
const WARM_SAMPLES: usize = 7;

/// The runs of the percentiles.
const PERCENTILE_RUNS: usize = 100;

/// Measures `run` 1 + [`WARM_SAMPLES`] + [`PERCENTILE_RUNS`] times. The
/// warm-up fills the file system caches a cold first start pays for; load
/// on the machine only ever adds time, so the fastest warm sample is the
/// closest to the true cost.
fn figures(mut run: impl FnMut() -> io::Result<Duration>) -> io::Result<Figures> {
    run()?;
    let mut warm_minimum = Duration::MAX;
    for _ in 0..WARM_SAMPLES {
        warm_minimum = warm_minimum.min(run()?);
    }
    let mut runs = (0..PERCENTILE_RUNS)
        .map(|_| run())
        .collect::<io::Result<Vec<_>>>()?;
    runs.sort();
    // Nearest rank: the p-th percentile of 100 sorted runs is run p.
    Ok(Figures {
        warm_minimum,
        p95: runs[94],
        p99: runs[98],
    })
}

#[test]
fn hook_startup_takes_the_warm_minimum_of_seven_samples() -> TestResult {
    let mut script = vec![1, 150, 120, 170, 130, 140, 160, 125];
    script.extend(1..=100);
    let mut calls = 0;
    let measured = figures(|| {
        let ms = script[calls];
        calls += 1;
        Ok(Duration::from_millis(ms))
    })?;
    assert_eq!(calls, 1 + WARM_SAMPLES + PERCENTILE_RUNS);
    assert_eq!(
        measured,
        Figures {
            warm_minimum: Duration::from_millis(120),
            p95: Duration::from_millis(95),
            p99: Duration::from_millis(99),
        }
    );
    Ok(())
}

#[test]
fn hook_startup_unmanaged_stand_down_p99_is_within_the_os_budget() -> TestResult {
    let fixture = Fixture::new()?;
    let plain = fixture.work.join("plain");
    fs::create_dir(&plain)?;
    let input = payload("PreToolUse", "session-1", &plain);
    let measured = figures(|| {
        let command = fixture.command("PreToolUse", &plain)?;
        let started = Instant::now();
        let output = run(command, &input)?;
        let took = started.elapsed();
        assert_silent(&output, "PreToolUse");
        Ok(took)
    })?;
    eprintln!("unmanaged stand-down: {measured:?}");
    // A process start on macOS costs several times what it costs on Linux,
    // so its budget is larger.
    let budget = Duration::from_millis(if cfg!(target_os = "macos") { 25 } else { 5 });
    assert!(
        measured.p99 < budget,
        "p99 {:?} is not under the budget of {budget:?}",
        measured.p99
    );
    Ok(())
}

#[test]
fn hook_startup_runs_with_an_empty_path() -> TestResult {
    let fixture = Fixture::new()?;
    let plain = fixture.work.join("plain");
    fs::create_dir(&plain)?;
    let repo = fixture.managed("main", "2.0", true)?;
    for dir in [&plain, &repo] {
        for event in EVENTS {
            let mut command = fixture.command(event, dir)?;
            command.env("PATH", "");
            let output = run(command, &payload(event, "session-1", dir))?;
            assert_eq!(output.status.code(), Some(0), "{event}");
            assert_eq!(String::from_utf8_lossy(&output.stdout), "", "{event}");
        }
    }
    assert!(!fixture.eawfd_ran());
    Ok(())
}
