//! `eawf setup` item `hub`: missing while no supervisor unit is installed,
//! fixed by `eawf hub install` over fake `systemctl` and `launchctl` and
//! one ping through the test supervisor, and degraded with the fix
//! `eawf hub install` when an older binary answers. No test installs a
//! real unit or starts a user service.
#![cfg(unix)]

use std::error::Error;
use std::ffi::OsString;
use std::fs::{self, File};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use eawf_cli::setup::SETUP_FILE;
use eawf_layout::Endpoint;
use eawf_layout::process::command;
use eawf_model::setup::{SetupAction, SetupEnvelope, SetupRecord, SetupRow, SetupStatus};
use eawf_platform::supervisor::{HubService, UnitFile, write_units};
use eawf_testkit::TestHome;
use eawf_testkit::supervisor::Supervisor;
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// A fake supervisor program: it logs each call, one line of arguments,
/// to `calls` beside itself, and exits 1 for `launchctl print`, which
/// reports the agent not loaded.
const FAKE_TOOL: &str = r#"#!/bin/sh
echo "$*" >> "$(dirname "$0")/calls"
[ "$1" = print ] && exit 1
exit 0
"#;

/// The fix of a hub that runs another build than this binary's.
const REINSTALL: &str = "eawf hub install";

/// How long a started hub may take to answer ready.
const READY_WAIT: Duration = Duration::from_secs(10);

/// Fake `systemctl` and `launchctl` on `PATH`, a home and an XDG
/// configuration folder, so the units land in a folder of the test.
struct FakeSupervisor {
    dir: TempDir,
}

impl FakeSupervisor {
    fn new() -> TestResult<Self> {
        let dir = TempDir::new()?;
        let bin = dir.path().join("bin");
        fs::create_dir_all(&bin)?;
        for tool in ["systemctl", "launchctl"] {
            fs::write(bin.join(tool), FAKE_TOOL)?;
            fs::set_permissions(bin.join(tool), fs::Permissions::from_mode(0o755))?;
        }
        fs::create_dir_all(dir.path().join("home"))?;
        Ok(Self { dir })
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

    /// Writes the units of `home`'s instance naming the `eawfd` of
    /// `bin_dir`, as `eawf hub install` there would.
    fn install_units(&self, home: &TestHome, bin_dir: &Path) -> TestResult {
        let service = HubService::new(home.instance(), bin_dir, &socket(home)?)?;
        let units: Vec<UnitFile> = if cfg!(target_os = "macos") {
            vec![service.launchd_agent()]
        } else {
            service.systemd_units().to_vec()
        };
        write_units(&self.units(), &units)?;
        Ok(())
    }

    /// Runs `<eawf> --json setup` with `args` in `home`.
    fn setup(&self, eawf: &Path, home: &TestHome, args: &[&str]) -> TestResult<Output> {
        let mut path = OsString::from(self.dir.path().join("bin"));
        if let Some(inherited) = std::env::var_os("PATH") {
            path.push(":");
            path.push(inherited);
        }
        let mut setup = command(eawf);
        home.select(&mut setup);
        Ok(setup
            .args(["--json", "setup"])
            .args(args)
            .current_dir(home.path())
            .env("PATH", path)
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("xdg"))
            .env_remove("EAWF_ROOT")
            .stdin(Stdio::null())
            .output()?)
    }
}

fn socket(home: &TestHome) -> TestResult<PathBuf> {
    match &home.roots().endpoint {
        Endpoint::Socket(path) => Ok(path.clone()),
        Endpoint::Pipe(_) => Err("a test home has a socket".into()),
    }
}

/// The `hub` row of a `--json` run.
fn hub_row(output: &Output) -> TestResult<SetupRow> {
    let document: Value =
        serde_json::from_slice(&output.stdout).map_err(|error| format!("{error}: {output:?}"))?;
    let envelope: SetupEnvelope = serde_json::from_value(document["result"].clone())?;
    Ok(envelope
        .rows
        .into_iter()
        .find(|row| row.item == "hub")
        .ok_or_else(|| format!("no hub row: {document}"))?)
}

/// The binary under test and the folder it is in.
fn this_eawf() -> (PathBuf, PathBuf) {
    let eawf = PathBuf::from(env!("CARGO_BIN_EXE_eawf"));
    let bin_dir = eawf.parent().map(Path::to_path_buf).unwrap_or_default();
    (eawf, bin_dir)
}

#[test]
fn setup_hub_plan_without_units_is_missing_asks_and_connects_nothing() -> TestResult {
    let supervisor = Supervisor::start()?;
    let fake = FakeSupervisor::new()?;
    let (eawf, _) = this_eawf();

    let row = hub_row(&fake.setup(&eawf, supervisor.home(), &["--plan"])?)?;

    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Missing, SetupAction::Planned),
        "{row:?}"
    );
    assert_eq!(row.fix.as_deref(), Some("eawf setup --answer hub=install"));
    let question = row.question.ok_or("no question")?;
    assert_eq!(question.id, "hub");
    assert_eq!(
        question.text,
        "Install and start the hub service for this user?"
    );
    let options: Vec<(&str, bool)> = question
        .options
        .iter()
        .map(|option| (option.id.as_str(), option.recommended))
        .collect();
    assert_eq!(options, [("install", true), ("skip", false)]);
    assert_eq!(supervisor.hub_pid(), None, "the check started a hub");
    assert_eq!(fake.calls(), Vec::<String>::new());
    assert!(!fake.units().exists());
    Ok(())
}

#[test]
fn setup_hub_answered_installs_through_the_supervisor_and_pings_this_build() -> TestResult {
    let supervisor = Supervisor::start()?;
    let home = supervisor.home();
    let fake = FakeSupervisor::new()?;
    let (eawf, bin_dir) = this_eawf();
    let instance = home.instance().to_owned();

    let output = fake.setup(&eawf, home, &["--answer", "hub=install"])?;

    let row = hub_row(&output)?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Ok, SetupAction::Fixed),
        "{row:?}"
    );
    assert!(
        row.detail
            .contains(&bin_dir.join("eawfd").display().to_string()),
        "{row:?}"
    );
    assert!(supervisor.hub_pid().is_some(), "the ping started no hub");
    let units: Vec<PathBuf> = if cfg!(target_os = "macos") {
        vec![fake.units().join(format!("dev.eawf.hub.{instance}.plist"))]
    } else {
        assert_eq!(
            fake.calls(),
            [
                "--user daemon-reload".to_owned(),
                format!("--user enable --now eawf-hub@{instance}.socket"),
            ]
        );
        vec![
            fake.units().join(format!("eawf-hub@{instance}.socket")),
            fake.units().join(format!("eawf-hub@{instance}.service")),
        ]
    };
    let record: SetupRecord = serde_json::from_slice(&fs::read(home.path().join(SETUP_FILE))?)?;
    let recorded: Vec<(&str, &Path)> = record
        .written
        .iter()
        .map(|row| (row.item.as_str(), row.path.as_path()))
        .collect();
    let expected: Vec<(&str, &Path)> = units.iter().map(|unit| ("hub", unit.as_path())).collect();
    assert_eq!(recorded, expected);

    // Installed and answering, the item asks nothing and installs nothing.
    let calls = fake.calls();
    let row = hub_row(&fake.setup(&eawf, home, &["--answer", "hub=install"])?)?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Ok, SetupAction::None),
        "{row:?}"
    );
    assert_eq!(fake.calls(), calls);
    Ok(())
}

#[test]
fn setup_hub_declined_installs_nothing() -> TestResult {
    let home = TestHome::new()?;
    let fake = FakeSupervisor::new()?;
    let (eawf, _) = this_eawf();
    let row = hub_row(&fake.setup(&eawf, &home, &["--answer", "hub=skip"])?)?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Missing, SetupAction::Declined),
        "{row:?}"
    );
    assert_eq!(fake.calls(), Vec::<String>::new());
    assert!(!home.path().join(SETUP_FILE).exists());
    Ok(())
}

/// A hub started from `<bin>/eawfd`, a copy the test may replace; killed
/// on drop.
struct CopiedHub {
    child: Child,
}

impl CopiedHub {
    fn start(home: &TestHome, eawfd: &Path) -> TestResult<Self> {
        let mut start = command(eawfd);
        home.select(&mut start);
        let child = start
            .args(["hub", "run", "--foreground"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut hub = Self { child };
        let socket = socket(home)?;
        let deadline = Instant::now() + READY_WAIT;
        loop {
            if let Some(status) = hub.child.try_wait()? {
                return Err(format!("the copied eawfd exited with {status}").into());
            }
            if let Ok(mut client) = eawf_testkit::Client::connect(&socket)
                && let Ok(answer) = client.call("daemon.ping", &json!({}))
                && answer["result"]["state"] == "ready"
            {
                return Ok(hub);
            }
            if Instant::now() >= deadline {
                return Err("the copied eawfd did not answer ready".into());
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Drop for CopiedHub {
    fn drop(&mut self) {
        // The hub may have exited already; either way it is gone once
        // wait returns.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Puts a new build in place of `exe`, the way an install does: a fresh
/// file renamed over the old one.
fn replace(exe: &Path) -> TestResult {
    let fresh = exe.with_extension("new");
    fs::copy(exe, &fresh)?;
    File::options()
        .write(true)
        .open(&fresh)?
        .set_modified(SystemTime::now() + Duration::from_secs(60))?;
    fs::rename(&fresh, exe)?;
    Ok(())
}

fn assert_reinstall(row: &SetupRow, found: &str) {
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Degraded, SetupAction::None),
        "{row:?}"
    );
    assert!(row.detail.contains(found), "{found}: {row:?}");
    assert_eq!(row.fix.as_deref(), Some(REINSTALL), "{row:?}");
    assert_eq!(row.question, None, "{row:?}");
}

#[test]
fn setup_hub_degraded_with_fix_eawf_hub_install_when_an_older_binary_answers() -> TestResult {
    let home = TestHome::new()?;
    let fake = FakeSupervisor::new()?;
    let (eawf, bin_dir) = this_eawf();
    let copies = TempDir::new()?;
    let copied_bin = fs::canonicalize(copies.path())?;
    let copied_eawf = copied_bin.join("eawf");
    let copied_eawfd = copied_bin.join("eawfd");
    fs::copy(&eawf, &copied_eawf)?;
    fs::copy(eawf_testkit::binary::eawfd()?, &copied_eawfd)?;
    let _hub = CopiedHub::start(&home, &copied_eawfd)?;
    let copied_unit = copied_eawfd.display().to_string();

    // The copied binaries' own units, with their own hub answering.
    fake.install_units(&home, &copied_bin)?;
    let row = hub_row(&fake.setup(&copied_eawf, &home, &["--plan"])?)?;
    assert_eq!(row.status, SetupStatus::Ok, "{row:?}");

    // To this binary those units run an older install.
    let row = hub_row(&fake.setup(&eawf, &home, &["--answer", "hub=install"])?)?;
    assert_reinstall(&row, &copied_unit);

    // Its own units, but the hub of the older install answers.
    fake.install_units(&home, &bin_dir)?;
    let row = hub_row(&fake.setup(&eawf, &home, &["--plan"])?)?;
    assert_reinstall(&row, &copied_unit);

    // The hub's file was replaced by a new build since it started.
    fake.install_units(&home, &copied_bin)?;
    replace(&copied_eawfd)?;
    let row = hub_row(&fake.setup(&copied_eawf, &home, &["--plan"])?)?;
    assert_reinstall(&row, "older build");
    assert_eq!(fake.calls(), Vec::<String>::new(), "nothing was installed");
    Ok(())
}
