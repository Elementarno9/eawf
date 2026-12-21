//! The probe of perf check 4: the p95 latency of 100 runs of `eawf-hook`
//! against a live hub.
//!
//! Usage: `perf-c4 --json`, as `cargo xtask perf` runs it, with
//! `EAWF_PERF_BIN_DIR` naming the folder that holds `eawfd` and
//! `eawf-hook`. It prints exactly one JSON row; the exit status is that of
//! [`eawf_testkit::perf::main`].
//!
//! The hub runs in a temporary home with one repository registered through
//! `repo.init`. Each run is one Claude Code event, the events taken in
//! turn, timed from the spawn of the hook to its exit.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    eawf_testkit::perf::main(probe::CHECK, probe::THRESHOLD, probe::measure)
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("perf-c4: the hub probes measure on Linux only");
    std::process::ExitCode::from(2)
}

#[cfg(target_os = "linux")]
mod probe {
    use std::fs;
    use std::io::{self, Write as _};
    use std::path::{Path, PathBuf};
    use std::process::{ExitStatus, Stdio};
    use std::time::{Duration, Instant};

    use eawf_layout::{Class, Repo, RuntimeKind, process};
    use eawf_model::repo_ops::{InitWorkspace, RepoInitParams};
    use eawf_testkit::perf::Row;
    use eawf_testkit::shipped::shipped;
    use eawf_testkit::{Hub, TestHome};
    use serde_json::json;

    /// The check number.
    pub const CHECK: u8 = 4;

    /// The pinned threshold.
    pub const THRESHOLD: &str = "hook p95 under 20 ms over 100 runs";

    /// The hook runs the threshold asks for.
    const RUNS: usize = 100;

    /// The p95 a pass stays under.
    const LIMIT: Duration = Duration::from_millis(20);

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

    /// The project code of the registered repository.
    const CODE: &str = "PERFH";

    /// What 100 hook runs gave.
    struct Runs {
        latencies: Vec<Duration>,
        failed: usize,
        health_rows: usize,
    }

    /// Starts a hub in a temporary home, registers one repository, runs
    /// the hook of the bin folder [`RUNS`] times in it and judges the
    /// runs.
    ///
    /// # Errors
    ///
    /// Returns the error of a fixture step, a hub that misses its start
    /// wait, a refused `repo.init`, a hook that cannot be started and a
    /// health log that cannot be read.
    pub fn measure() -> io::Result<Row> {
        let hook = shipped("eawf-hook")?;
        let fixtures = tempfile::Builder::new().prefix("eawf-perf-c4-").tempdir()?;
        let user_home = fixtures.path().join("home");
        fs::create_dir(&user_home)?;
        let hub = TestHome::new()?.spawn()?;
        let repo = init_repo(&hub, &fixtures.path().join("repo"))?;
        let mut runs = Runs {
            latencies: Vec::with_capacity(RUNS),
            failed: 0,
            health_rows: 0,
        };
        for run in 0..RUNS {
            let started = Instant::now();
            let status = run_hook(&hook, EVENTS[run % EVENTS.len()], &repo, &user_home, &hub)?;
            runs.latencies.push(started.elapsed());
            if !status.success() {
                runs.failed += 1;
            }
        }
        runs.health_rows = health_rows(&repo)?;
        Ok(row(&runs))
    }

    /// Makes `dir` an empty git repository and registers it with `hub`
    /// through `repo.init`; returns its canonical path.
    fn init_repo(hub: &Hub, dir: &Path) -> io::Result<PathBuf> {
        fs::create_dir(dir)?;
        let status = process::command("git")
            .args(["init", "--quiet", "--initial-branch=main"])
            .arg(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!("git init exited with {status}")));
        }
        let dir = fs::canonicalize(dir)?;
        let params = RepoInitParams {
            idempotency_key: "perf-c4-init".to_owned(),
            cwd: dir.clone(),
            code: Some(CODE.to_owned()),
            name: None,
            profiles: Vec::new(),
            integration_branch: Some("main".to_owned()),
            workspace: InitWorkspace::None,
            commit: false,
            plan_only: false,
            dry_run: false,
        };
        let answer = hub
            .client()?
            .call("repo.init", &serde_json::to_value(&params)?)?;
        if answer.get("error").is_some() || answer["result"]["status"] == "refused" {
            return Err(io::Error::other(format!("repo.init answered {answer}")));
        }
        Ok(dir)
    }

    /// Runs the hook for `event` in `repo` once, with a cleared
    /// environment holding `PATH`, the temporary `HOME` and the hub home,
    /// and the event's payload on standard input.
    fn run_hook(
        hook: &Path,
        event: &str,
        repo: &Path,
        user_home: &Path,
        hub: &Hub,
    ) -> io::Result<ExitStatus> {
        let mut child = process::command(hook)
            .arg(event)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", user_home)
            .env("EAWF_HOME", hub.home().path())
            .current_dir(repo)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let payload = json!({ "session_id": "perf-c4", "cwd": repo, "hook_event_name": event });
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload.to_string().as_bytes())?;
        }
        child.wait()
    }

    /// The rows of the hook health log of `repo`; none when it is absent.
    fn health_rows(repo: &Path) -> io::Result<usize> {
        let repo = Repo {
            main_root: repo.to_path_buf(),
            class: Class::Managed,
        };
        match fs::read_to_string(repo.runtime(RuntimeKind::Hooks)?.join(HEALTH_FILE)) {
            Ok(text) => Ok(text.lines().filter(|line| !line.is_empty()).count()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(0),
            Err(error) => Err(error),
        }
    }

    /// The nearest-rank p95 of `latencies`; `None` for no run.
    fn p95(latencies: &[Duration]) -> Option<Duration> {
        let mut sorted = latencies.to_vec();
        sorted.sort_unstable();
        let rank = (sorted.len() * 95).div_ceil(100);
        sorted.get(rank.checked_sub(1)?).copied()
    }

    /// Judges `runs`: a pass needs all [`RUNS`] runs, each exiting 0, no
    /// health row, which would mean a run did not reach the hub, and a p95
    /// under [`LIMIT`].
    fn row(runs: &Runs) -> Row {
        let p95 = p95(&runs.latencies);
        let shown = p95.map_or("none".to_owned(), |p95| {
            format!("{:.2} ms", p95.as_secs_f64() * 1_000.0)
        });
        Row {
            check: CHECK,
            threshold: THRESHOLD,
            measured: format!(
                "p95 {shown} over {} runs, {} nonzero exits, {} health rows",
                runs.latencies.len(),
                runs.failed,
                runs.health_rows
            ),
            pass: runs.latencies.len() == RUNS
                && runs.failed == 0
                && runs.health_rows == 0
                && p95.is_some_and(|p95| p95 < LIMIT),
        }
    }
}
