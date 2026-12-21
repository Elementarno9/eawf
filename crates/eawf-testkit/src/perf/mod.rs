//! The probes of the hub checks `cargo xtask perf` measures. Each runs the
//! built `eawfd` in a temporary [`TestHome`], measures one check over a
//! window its caller chooses (a probe binary passes the spec's values, a
//! test short ones) and turns the measurement into the one row the probe
//! prints. A row passes only when the measurement meets the threshold at
//! the spec's full window, so a short run never reports a pass it did not
//! earn.
//!
//! Linux only: the probes read the hub's memory, CPU time, threads and
//! descriptors from `/proc` and evict the page cache with
//! `posix_fadvise`, which only Linux offers.

pub mod c1;
pub mod c2;
pub mod c3;
pub mod c6;
pub mod c7;

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::Endpoint;
use eawf_model::domain::{AppendKind, RecordAppendRequest};
use eawf_model::entity_read::{EntityGroup, EntityListParams};
use eawf_model::hub_control::ShutdownParams;
use eawf_model::repo_ops::{InitWorkspace, RepoInitParams};
use serde_json::{Map, Value, json};

use crate::{Client, TestHome};

/// How long the hub may take to bind, answer ready, or exit after a
/// shutdown before the probe gives up.
const START_WAIT: Duration = Duration::from_secs(10);

/// The pause between two looks at a hub that is starting or stopping.
const POLL: Duration = Duration::from_micros(200);

/// The variable naming the release folder `cargo xtask perf` gives every
/// probe; the probe runs the `eawfd` in it.
const BIN_DIR_VAR: &str = "EAWF_PERF_BIN_DIR";

/// One printed line of a probe: the check, its pinned threshold, what was
/// measured and whether it met the threshold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The check number.
    pub check: u8,
    /// The pinned threshold, as in the check table of `cargo xtask perf`.
    pub threshold: &'static str,
    /// What the probe measured, in words and numbers.
    pub measured: String,
    /// Whether the measurement met the threshold.
    pub pass: bool,
}

impl Row {
    /// Returns the row as the one JSON line `cargo xtask perf` reads:
    /// `check`, `threshold`, `measured` and `outcome` (`pass` or `fail`).
    #[must_use]
    pub fn line(&self) -> String {
        json!({
            "check": self.check,
            "threshold": self.threshold,
            "measured": self.measured,
            "outcome": if self.pass { "pass" } else { "fail" },
        })
        .to_string()
    }
}

/// Runs a probe binary: checks its command line and environment, runs
/// `measure` and prints its row.
///
/// # Arguments
///
/// * `check` - the check number, for the row printed when `measure` fails.
/// * `threshold` - the check's pinned threshold, for that row too.
/// * `measure` - measures the check at the spec's window.
///
/// # Returns
///
/// Exit status 0 when the row passes and 1 when it fails, a failed
/// measurement included, which prints a failing row naming the error; 2
/// with no row for any argument but `--json` or an unset
/// `EAWF_PERF_BIN_DIR`.
pub fn main(
    check: u8,
    threshold: &'static str,
    measure: impl FnOnce() -> io::Result<Row>,
) -> ExitCode {
    let probe = format!("perf-c{check}");
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    if argv != ["--json"] {
        eprintln!("{probe}: usage: {probe} --json");
        return ExitCode::from(2);
    }
    if std::env::var_os(BIN_DIR_VAR).is_none() {
        eprintln!("{probe}: {BIN_DIR_VAR} must name the folder holding eawfd");
        return ExitCode::from(2);
    }
    let row = measure().unwrap_or_else(|error| {
        eprintln!("{probe}: {error}");
        Row {
            check,
            threshold,
            measured: format!("probe failed: {error}"),
            pass: false,
        }
    });
    println!("{}", row.line());
    if row.pass {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// A running `eawfd` in a [`TestHome`], killed on drop unless it was shut
/// down first.
#[derive(Debug)]
struct Daemon {
    child: Child,
    socket: PathBuf,
}

impl Daemon {
    /// Starts `eawfd` in `home`, with its log kept to the home's log file.
    fn start(home: &TestHome) -> io::Result<Self> {
        let socket = match &home.roots().endpoint {
            Endpoint::Socket(path) => path.clone(),
            Endpoint::Pipe(_) => return Err(io::Error::other("a Linux test home has a socket")),
        };
        let child = home.eawfd().stderr(Stdio::null()).spawn()?;
        Ok(Self { child, socket })
    }

    /// The hub's process id.
    fn pid(&self) -> u32 {
        self.child.id()
    }

    /// Opens a new connection.
    fn client(&self) -> io::Result<Client> {
        Client::connect(&self.socket)
    }

    /// Connects as soon as the hub accepts, returning the connection.
    fn first_connect(&mut self) -> io::Result<Client> {
        self.wait_for("accept a connection", |daemon| daemon.client().ok())
    }

    /// Waits until `daemon.ping` answers ready and returns that
    /// connection.
    fn ready(&mut self) -> io::Result<Client> {
        let mut client = self.first_connect()?;
        self.wait_for("answer ready", |_| {
            ping(&mut client)
                .ok()
                .filter(|state| state == "ready")
                .map(drop)
        })?;
        Ok(client)
    }

    /// Polls `look` until it gives a value, failing when the hub exits or
    /// [`START_WAIT`] passes first.
    fn wait_for<T>(
        &mut self,
        what: &str,
        mut look: impl FnMut(&Self) -> Option<T>,
    ) -> io::Result<T> {
        let deadline = Instant::now() + START_WAIT;
        loop {
            if let Some(found) = look(self) {
                return Ok(found);
            }
            if let Some(status) = self.child.try_wait()? {
                return Err(io::Error::other(format!(
                    "eawfd exited with {status} before it would {what}"
                )));
            }
            if Instant::now() > deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("eawfd did not {what} within {} s", START_WAIT.as_secs()),
                ));
            }
            thread::sleep(POLL);
        }
    }

    /// Asks the hub to shut down, which commits and stops every writer,
    /// and waits until the process has exited.
    fn shutdown(mut self, client: &mut Client) -> io::Result<()> {
        call(
            client,
            "daemon.shutdown",
            serde_json::to_value(&ShutdownParams {
                idempotency_key: "perf-shutdown".to_owned(),
            })
            .map_err(io::Error::other)?,
        )?;
        let deadline = Instant::now() + START_WAIT;
        while self.child.try_wait()?.is_none() {
            if Instant::now() > deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "eawfd did not exit after daemon.shutdown",
                ));
            }
            thread::sleep(POLL);
        }
        Ok(())
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        // The process may have exited already; either way it is gone once
        // wait returns.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Sends one request and returns its `result`.
///
/// # Errors
///
/// Returns the connection's error, and an error naming the method when
/// the hub answers a JSON-RPC error or a result with `status: "refused"`.
fn call(client: &mut Client, method: &str, params: Value) -> io::Result<Value> {
    let mut answer = client.call(method, &params)?;
    if let Some(error) = answer.get("error") {
        return Err(io::Error::other(format!("{method}: {error}")));
    }
    let result = answer["result"].take();
    if result["status"] == "refused" {
        return Err(io::Error::other(format!("{method} refused: {result}")));
    }
    Ok(result)
}

/// Sends `daemon.ping` and returns the state it answers.
fn ping(client: &mut Client) -> io::Result<String> {
    let result = call(client, "daemon.ping", json!({}))?;
    result["state"]
        .as_str()
        .map(str::to_owned)
        .ok_or_else(|| io::Error::other(format!("daemon.ping answered {result}")))
}

/// Creates `count` empty git repositories below `parent` and registers
/// each through `repo.init` on the hub `client` talks to, as projects
/// `PERF0`, `PERF1` and so on. Returns their main checkouts.
fn init_repos(client: &mut Client, parent: &Path, count: usize) -> io::Result<Vec<PathBuf>> {
    (0..count)
        .map(|number| {
            let dir = parent.join(format!("repo{number}"));
            std::fs::create_dir_all(&dir)?;
            let status = eawf_layout::process::command("git")
                .args(["init", "--quiet", "--initial-branch=main"])
                .arg(&dir)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .status()?;
            if !status.success() {
                return Err(io::Error::other(format!("git init exited with {status}")));
            }
            let dir = std::fs::canonicalize(dir)?;
            call(
                client,
                "repo.init",
                serde_json::to_value(&RepoInitParams {
                    idempotency_key: format!("perf-init-{number}"),
                    cwd: dir.clone(),
                    code: Some(format!("PERF{number}")),
                    name: None,
                    profiles: Vec::new(),
                    integration_branch: Some("main".to_owned()),
                    workspace: InitWorkspace::None,
                    commit: false,
                    plan_only: false,
                    dry_run: false,
                })
                .map_err(io::Error::other)?,
            )?;
            Ok(dir)
        })
        .collect()
}

/// Appends one audit record under `key` to the repository at `repo`.
fn append(client: &mut Client, repo: &Path, key: String) -> io::Result<()> {
    let mut record = Map::new();
    record.insert("note".to_owned(), Value::from("perf probe"));
    call(
        client,
        "domain.record.append",
        serde_json::to_value(&RecordAppendRequest {
            cwd: repo.to_path_buf(),
            kind: AppendKind::Audit,
            record,
            idempotency_key: key,
        })
        .map_err(io::Error::other)?,
    )
    .map(drop)
}

/// Lists the Milestones of the repository at `cwd`, which loads it on the
/// hub when it is not loaded yet.
fn read(client: &mut Client, cwd: &Path) -> io::Result<()> {
    call(
        client,
        "entity.list",
        serde_json::to_value(&EntityListParams {
            cwd: cwd.to_path_buf(),
            group: EntityGroup::Milestone,
        })
        .map_err(io::Error::other)?,
    )
    .map(drop)
}

/// A fresh folder for fixture repositories, in the temporary folder of
/// the system; removed on drop.
fn fixtures() -> io::Result<tempfile::TempDir> {
    tempfile::Builder::new().prefix("eawf-perf-").tempdir()
}

/// Milliseconds of `duration`, for the measured text.
fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}
