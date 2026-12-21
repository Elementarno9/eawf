//! A hub that runs an older build of its executable: once the file the
//! hub started from is replaced on disk, the next verb prints one hint
//! and keeps its answer and exit, and the doctor's hub check warns. The
//! check reads the connect ping and sends no call of its own.
#![cfg(unix)]

use std::error::Error;
use std::fs::{self, File};
use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use eawf_layout::Endpoint;
use eawf_layout::process::command;
use eawf_testkit::TestHome;
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// How long the copied hub may take to answer ready.
const READY_WAIT: Duration = Duration::from_secs(10);

/// A hub started from a copy of `eawfd` in a folder of the test's own,
/// so the test may replace its executable; killed on drop.
struct CopiedHub {
    child: Child,
    exe: PathBuf,
    home: TestHome,
    _bin: TempDir,
}

impl CopiedHub {
    fn start() -> TestResult<Self> {
        let home = TestHome::new()?;
        let bin = TempDir::new()?;
        let exe = bin
            .path()
            .join(format!("eawfd{}", std::env::consts::EXE_SUFFIX));
        fs::copy(eawf_testkit::binary::eawfd()?, &exe)?;
        let child = command(&exe)
            .args(["hub", "run", "--foreground"])
            .env("EAWF_HOME", home.path())
            .env_remove("EAWF_INSTANCE")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut hub = Self {
            child,
            exe: fs::canonicalize(exe)?,
            home,
            _bin: bin,
        };
        hub.wait_ready()?;
        Ok(hub)
    }

    fn wait_ready(&mut self) -> TestResult {
        let Endpoint::Socket(socket) = &self.home.roots().endpoint else {
            return Err("a test home has a socket".into());
        };
        let deadline = Instant::now() + READY_WAIT;
        while Instant::now() < deadline {
            if let Some(status) = self.child.try_wait()? {
                return Err(format!("the copied eawfd exited with {status}").into());
            }
            if let Ok(mut client) = eawf_testkit::Client::connect(socket)
                && let Ok(answer) = client.call("daemon.ping", &json!({}))
                && answer["result"]["state"] == "ready"
            {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(5));
        }
        Err("the copied eawfd did not answer ready".into())
    }

    /// Puts a new build in place of the running hub's executable, the way
    /// an install does: a fresh file renamed over the old one.
    fn replace_executable(&self) -> TestResult {
        let fresh = self.exe.with_extension("new");
        fs::copy(&self.exe, &fresh)?;
        File::options()
            .write(true)
            .open(&fresh)?
            .set_modified(SystemTime::now() + Duration::from_secs(60))?;
        fs::rename(&fresh, &self.exe)?;
        Ok(())
    }

    fn eawf(&self, args: &[&str]) -> TestResult<Output> {
        Ok(command(env!("CARGO_BIN_EXE_eawf"))
            .args(args)
            .current_dir(self.home.path())
            .env("EAWF_HOME", self.home.path())
            .env_remove("EAWF_INSTANCE")
            .env_remove("EAWF_ROOT")
            .stdin(Stdio::null())
            .output()?)
    }
}

impl Drop for CopiedHub {
    fn drop(&mut self) {
        // The hub may have exited already; either way it is gone once wait
        // returns.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn document(output: &Output) -> TestResult<Value> {
    Ok(serde_json::from_slice(&output.stdout)?)
}

/// The hub check of `eawf doctor --json`.
fn hub_check(output: &Output) -> TestResult<Value> {
    Ok(document(output)?["result"]["checks"][0].clone())
}

fn hint(exe: &Path) -> String {
    format!(
        "eawf: the hub runs an older build of {}; run eawf hub restart\n",
        exe.display()
    )
}

#[test]
fn stale_build_hint_once_the_hubs_executable_is_replaced_keeping_the_exit() -> TestResult {
    let hub = CopiedHub::start()?;
    let doctor = ["--json", "doctor", "--check", "hub.supervision"];

    let current = hub.eawf(&["--json", "hub", "status"])?;
    assert_eq!(current.status.code(), Some(0), "{}", stderr(&current));
    assert_eq!(stderr(&current), "", "the hub runs the build on disk");
    let checked = hub.eawf(&doctor)?;
    assert_eq!(
        hub_check(&checked)?["status"],
        "pass",
        "{}",
        stderr(&checked)
    );

    hub.replace_executable()?;

    let stale = hub.eawf(&["--json", "hub", "status"])?;
    assert_eq!(stale.status.code(), Some(0), "{}", stderr(&stale));
    assert_eq!(stderr(&stale), hint(&hub.exe));
    let (before, after) = (document(&current)?, document(&stale)?);
    assert_eq!(after["status"], "ok");
    assert_eq!(after["result"]["pid"], before["result"]["pid"]);

    // A refusal keeps its own exit; the hint is the only added line.
    let refused = hub.eawf(&["repo", "remove", "ZZZ"])?;
    assert_eq!(refused.status.code(), Some(1), "{}", stderr(&refused));
    assert!(
        stderr(&refused).starts_with(&hint(&hub.exe)),
        "{}",
        stderr(&refused)
    );
    assert_eq!(stderr(&refused).matches("older build").count(), 1);

    let checked = hub.eawf(&doctor)?;
    assert_eq!(checked.status.code(), Some(0), "a warning exits 0");
    let check = hub_check(&checked)?;
    assert_eq!(check["name"], "hub.supervision");
    assert_eq!(check["status"], "warn", "{check}");
    assert_eq!(
        check["message"],
        format!(
            "degraded: the hub runs an older build of {}; run eawf hub restart",
            hub.exe.display()
        )
    );
    Ok(())
}

/// Answers every frame of one connection on `listener` with a ready ping
/// that names no executable, and returns the method of each frame.
fn record_methods(listener: &UnixListener) -> TestResult<Vec<String>> {
    let (stream, _) = listener.accept()?;
    let mut writer = stream.try_clone()?;
    let mut methods = Vec::new();
    for line in BufReader::new(stream).lines() {
        let request: Value = serde_json::from_str(&line?)?;
        methods.push(request["method"].as_str().unwrap_or_default().to_owned());
        let answer = json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "result": {"protocol": "1.0", "state": "ready"},
        });
        writeln!(writer, "{answer}")?;
    }
    Ok(methods)
}

#[test]
fn stale_build_check_reads_the_connect_ping_and_sends_no_other_call() -> TestResult {
    let home = TestHome::new()?;
    let Endpoint::Socket(socket) = &home.roots().endpoint else {
        return Err("a test home has a socket".into());
    };
    if let Some(folder) = socket.parent() {
        fs::create_dir_all(folder)?;
    }
    let listener = UnixListener::bind(socket)?;
    let recorder = thread::spawn(move || record_methods(&listener).map_err(|e| e.to_string()));

    let output = command(env!("CARGO_BIN_EXE_eawf"))
        .args(["--json", "hub", "ping"])
        .current_dir(home.path())
        .env("EAWF_HOME", home.path())
        .env_remove("EAWF_INSTANCE")
        .env_remove("EAWF_ROOT")
        .stdin(Stdio::null())
        .output()?;

    assert_eq!(output.status.code(), Some(0), "{}", stderr(&output));
    let methods = recorder.join().map_err(|_| "the recorder panicked")??;
    assert_eq!(
        methods,
        ["daemon.ping", "daemon.ping"],
        "the connect ping, then the verb's own call"
    );
    Ok(())
}
