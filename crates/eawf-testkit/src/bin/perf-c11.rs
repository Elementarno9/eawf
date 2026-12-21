//! The probe of perf check 11: 100 hook events on a stopped hub add no
//! `hub_unreachable` row to the hook health log.
//!
//! Usage: `perf-c11 --json`, as `cargo xtask perf` runs it, with
//! `EAWF_PERF_BIN_DIR` naming the folder that holds `eawfd` and
//! `eawf-hook`. It prints exactly one JSON row; the exit status is that of
//! [`eawf_testkit::perf::main`].
//!
//! The test kit's socket-activation supervisor holds the hub socket of a
//! temporary home while no hub runs, and the first hook event starts the
//! hub through it, as the systemd socket unit does. The registered
//! repository is written by hand, since any request would start the hub
//! before the first event.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    eawf_testkit::perf::main(probe::CHECK, probe::THRESHOLD, probe::measure)
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("perf-c11: the hub probes measure on Linux only");
    std::process::ExitCode::from(2)
}

#[cfg(target_os = "linux")]
mod probe {
    use std::fs;
    use std::io::{self, Write as _};
    use std::path::Path;
    use std::process::{ExitStatus, Stdio};

    use eawf_layout::{Class, Repo, RuntimeKind, process};
    use eawf_store::registry::{Registry, RepoEntry, repo_id};
    use eawf_testkit::perf::Row;
    use eawf_testkit::shipped::shipped;
    use eawf_testkit::supervisor::Supervisor;
    use serde_json::{Value, json};

    /// The check number.
    pub const CHECK: u8 = 11;

    /// The pinned threshold.
    pub const THRESHOLD: &str = "no hub_unreachable row after 100 hook events on a stopped hub";

    /// The hook events the threshold asks for.
    const EVENTS_RUN: usize = 100;

    /// The Claude Code events the plugin registers, run in turn.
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

    /// The hook health log in the repository's hook runtime folder.
    const HEALTH_FILE: &str = "health.jsonl";

    /// The registry's file name in the hub home.
    const REGISTRY_FILE: &str = "registry.json";

    /// The code of a health row of a missed hub.
    const UNREACHABLE: &str = "hub_unreachable";

    /// The project code of the registered repository.
    const CODE: &str = "PERFC";

    /// What 100 hook events on a stopped hub gave.
    struct Events {
        run: usize,
        failed: usize,
        hub_started: bool,
        health_codes: Vec<String>,
    }

    /// Binds the hub socket of a temporary home under the supervisor with
    /// no hub running, registers one repository, runs the hook of the bin
    /// folder for [`EVENTS_RUN`] events in it and judges the events.
    ///
    /// # Errors
    ///
    /// Returns the error of a fixture step, a supervisor that cannot bind
    /// the socket, a hook that cannot be started and a health log that
    /// cannot be read.
    pub fn measure() -> io::Result<Row> {
        let hook = shipped("eawf-hook")?;
        let fixtures = tempfile::Builder::new()
            .prefix("eawf-perf-c11-")
            .tempdir()?;
        let user_home = fixtures.path().join("home");
        fs::create_dir(&user_home)?;
        let supervisor = Supervisor::start()?;
        let repo = managed_repo(&fixtures.path().join("repo"))?;
        register(&supervisor, &repo)?;
        let mut events = Events {
            run: 0,
            failed: 0,
            hub_started: false,
            health_codes: Vec::new(),
        };
        for event in EVENTS.iter().cycle().take(EVENTS_RUN) {
            let status = run_hook(&hook, event, &repo, &user_home, &supervisor)?;
            events.run += 1;
            if !status.success() {
                events.failed += 1;
            }
        }
        events.hub_started = supervisor.hub_pid().is_some();
        events.health_codes = health_codes(&repo)?;
        Ok(row(&events))
    }

    /// Makes `dir` a git repository holding a managed tree of project
    /// [`CODE`]; returns it with its canonical path.
    fn managed_repo(dir: &Path) -> io::Result<Repo> {
        fs::create_dir(dir)?;
        let status = process::command("git")
            .args(["init", "--quiet"])
            .arg(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!("git init exited with {status}")));
        }
        let repo = Repo {
            main_root: fs::canonicalize(dir)?,
            class: Class::Managed,
        };
        if let Some(folder) = repo.decisions().parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(repo.decisions(), "")?;
        fs::write(
            repo.config(),
            format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{CODE}\"\n"),
        )?;
        Ok(repo)
    }

    /// Writes the registry of the supervised home with `repo` as its one
    /// repository.
    fn register(supervisor: &Supervisor, repo: &Repo) -> io::Result<()> {
        let common_dir = repo.main_root.join(".git");
        let entry = RepoEntry {
            code: CODE.parse().map_err(io::Error::other)?,
            repo_id: repo_id(&common_dir).map_err(io::Error::other)?,
            main_root: repo.main_root.clone(),
            common_dir: Some(common_dir),
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse().map_err(io::Error::other)?,
        };
        Registry {
            repos: [(CODE.to_owned(), entry)].into(),
            ..Registry::default()
        }
        .write(&supervisor.home().roots().hub_home.join(REGISTRY_FILE))
        .map_err(io::Error::other)
    }

    /// Runs the hook for `event` in `repo` once, with a cleared
    /// environment holding `PATH`, the temporary `HOME` and the hub home,
    /// and the event's payload on standard input.
    fn run_hook(
        hook: &Path,
        event: &str,
        repo: &Repo,
        user_home: &Path,
        supervisor: &Supervisor,
    ) -> io::Result<ExitStatus> {
        let mut child = process::command(hook)
            .arg(event)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", user_home)
            .env("EAWF_HOME", supervisor.home().path())
            .current_dir(&repo.main_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let payload = json!({
            "session_id": "perf-c11",
            "cwd": repo.main_root,
            "hook_event_name": event,
        });
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload.to_string().as_bytes())?;
        }
        child.wait()
    }

    /// The `code` of every row of the hook health log of `repo`; none when
    /// the log is absent.
    fn health_codes(repo: &Repo) -> io::Result<Vec<String>> {
        let text = match fs::read_to_string(repo.runtime(RuntimeKind::Hooks)?.join(HEALTH_FILE)) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        text.lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                let row: Value = serde_json::from_str(line)?;
                Ok(row["code"].as_str().unwrap_or_default().to_owned())
            })
            .collect()
    }

    /// Judges `events`: a pass needs all [`EVENTS_RUN`] events, each
    /// exiting 0, a hub that one of them started through the supervisor,
    /// and an empty health log. Any row fails, not only `hub_unreachable`:
    /// under a supervisor every other hub row also means an event that
    /// reached no hub.
    fn row(events: &Events) -> Row {
        let unreachable = events
            .health_codes
            .iter()
            .filter(|code| *code == UNREACHABLE)
            .count();
        Row {
            check: CHECK,
            threshold: THRESHOLD,
            measured: format!(
                "{} hook events, {} nonzero exits, {} health rows ({unreachable} {UNREACHABLE}), hub {}",
                events.run,
                events.failed,
                events.health_codes.len(),
                if events.hub_started {
                    "started by an event"
                } else {
                    "never started"
                }
            ),
            pass: events.run == EVENTS_RUN
                && events.failed == 0
                && events.hub_started
                && events.health_codes.is_empty(),
        }
    }
}
