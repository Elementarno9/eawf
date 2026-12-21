//! The probes of the hub checks `cargo xtask perf` measures. Each runs the
//! built `eawfd` in a temporary [`TestHome`], measures one check over a
//! window its caller chooses (a probe binary passes the spec's values, a
//! test short ones) and turns the measurement into the one row the probe
//! prints. A row passes only when the measurement meets the threshold at
//! the spec's full window, so a short run never reports a pass it did not
//! earn. Given a [`Shadow`], the hub of every probe serves that tree, as
//! one of its repositories where the check counts them, and the row names
//! it.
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
use eawf_store::import::shadow::ShadowFolders;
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

/// The variable that names a shadow import for every hub probe to serve:
/// a converted tree whose folder is named after its project code.
pub const TREE_VAR: &str = "EAWF_PERF_TREE";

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
/// hub when it is not loaded yet, and returns how many it listed.
fn read(client: &mut Client, cwd: &Path) -> io::Result<usize> {
    let result = call(
        client,
        "entity.list",
        serde_json::to_value(&EntityListParams {
            cwd: cwd.to_path_buf(),
            group: EntityGroup::Milestone,
        })
        .map_err(io::Error::other)?,
    )?;
    result["rows"]
        .as_array()
        .map(Vec::len)
        .ok_or_else(|| io::Error::other(format!("entity.list answered {result}")))
}

/// A shadow import a probe's hub serves: a converted tree whose folder is
/// named after its project code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shadow {
    folder: PathBuf,
    code: String,
}

impl Shadow {
    /// The shadow import [`TREE_VAR`] names; `None` when it is unset.
    ///
    /// # Errors
    ///
    /// The errors of [`Shadow::new`].
    pub fn from_env() -> io::Result<Option<Self>> {
        std::env::var_os(TREE_VAR)
            .map(|folder| Self::new(folder.into()))
            .transpose()
    }

    /// The shadow import in `folder`.
    ///
    /// # Errors
    ///
    /// Returns an error when the folder's name is no project code in
    /// UTF-8.
    pub fn new(folder: PathBuf) -> io::Result<Self> {
        let code = folder
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| io::Error::other("a shadow import is named after its code"))?
            .to_owned();
        Ok(Self { folder, code })
    }

    /// The folder of the shadow import.
    #[must_use]
    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// The tree in words, as a row names it: `shadow import <CODE>`.
    #[must_use]
    pub fn describe(&self) -> String {
        format!("shadow import {}", self.code)
    }

    /// Links the tree into the shadow folder of `home`, where its hub
    /// serves it read-only, and returns the path it serves it at.
    fn link(&self, home: &TestHome) -> io::Result<PathBuf> {
        let live = ShadowFolders::new(&home.roots().hub_home, &self.code).live;
        if let Some(shadows) = live.parent() {
            std::fs::create_dir_all(shadows)?;
        }
        std::os::unix::fs::symlink(&self.folder, &live)?;
        Ok(live)
    }
}

/// The shadow import a probe's hub served, as its row names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Opened {
    /// The tree in words, such as `shadow import EAWF`.
    pub tree: String,
    /// The Milestones the hub listed from it.
    pub milestones: usize,
}

impl std::fmt::Display for Opened {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} open with {} Milestones listed",
            self.tree, self.milestones
        )
    }
}

/// The repositories a probe's hub serves: generated ones registered
/// through `repo.init`, and the shadow import, when one is given, linked
/// into the home as one more.
#[derive(Debug)]
struct Repos {
    /// The main checkouts of the generated repositories.
    generated: Vec<PathBuf>,
    /// Where the hub serves the shadow import, and the tree in words.
    shadow: Option<(PathBuf, String)>,
}

impl Repos {
    /// Serves `count` repositories on the hub `client` talks to in `home`:
    /// the shadow import, when given, is one of them and the rest are
    /// generated below `parent`.
    fn create(
        client: &mut Client,
        home: &TestHome,
        parent: &Path,
        count: usize,
        shadow: Option<&Shadow>,
    ) -> io::Result<Self> {
        let shadow = shadow
            .map(|shadow| Ok::<_, io::Error>((shadow.link(home)?, shadow.describe())))
            .transpose()?;
        let generated = init_repos(
            client,
            parent,
            count.saturating_sub(usize::from(shadow.is_some())),
        )?;
        Ok(Self { generated, shadow })
    }

    /// How many repositories the hub serves.
    fn count(&self) -> usize {
        self.generated.len() + usize::from(self.shadow.is_some())
    }

    /// Every repository the hub serves, the shadow import last.
    fn all(&self) -> Vec<PathBuf> {
        let mut all = self.generated.clone();
        all.extend(self.shadow.iter().map(|(served, _)| served.clone()));
        all
    }

    /// Opens the shadow import on the hub `client` talks to by listing
    /// its Milestones; `None` without one.
    fn open_shadow(&self, client: &mut Client) -> io::Result<Option<Opened>> {
        self.shadow
            .as_ref()
            .map(|(served, tree)| {
                Ok(Opened {
                    tree: tree.clone(),
                    milestones: read(client, served)?,
                })
            })
            .transpose()
    }
}

/// `, <opened>` for a row whose hub served a shadow import, else nothing.
fn served(opened: Option<&Opened>) -> String {
    opened.map_or_else(String::new, |opened| format!(", {opened}"))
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
