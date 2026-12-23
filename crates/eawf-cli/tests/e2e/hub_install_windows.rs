//! `eawf hub install` on Windows as a standard user: it writes the
//! autostart value of a test instance under the current user's `Run` key,
//! naming the `eawfd.exe` of the install record's `bin_dir`, and starts
//! the hub. The test writes the real key and removes it again.
#![cfg(windows)]

use std::error::Error;
use std::fs;
use std::io::{self, Read as _};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use eawf_platform::supervisor::{RUN_KEY, read_run_value, remove_run_value};
use eawf_testkit::TestHome;
use serde_json::Value;

type TestResult = Result<(), Box<dyn Error>>;

/// How long the output pipes of an exited `eawf` may stay open: past it,
/// a process `eawf` started holds a copy of one.
const PIPE_CLOSE_WAIT: Duration = Duration::from_secs(10);

/// Runs `command` with its stdout and stderr piped, waits for it to exit
/// and returns what it printed.
///
/// Unlike [`Command::output`], which reads until every copy of each pipe
/// closes, it waits at most 10 s for end of file once the process exited,
/// so a long-lived grandchild that inherited a pipe fails the test fast
/// and by name instead of hanging it.
///
/// # Errors
///
/// Returns the spawn or wait error, or an error naming the exit status
/// when the pipes stay open past the deadline.
pub(crate) fn output_once_exited(command: &mut Command) -> Result<Output, Box<dyn Error>> {
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Read both pipes while the process runs, so that a full pipe cannot
    // stall it before it exits.
    let (sender, received) = mpsc::channel();
    let pipes: [Box<dyn io::Read + Send>; 2] = [
        Box::new(child.stdout.take().ok_or("no stdout pipe")?),
        Box::new(child.stderr.take().ok_or("no stderr pipe")?),
    ];
    for (index, mut pipe) in pipes.into_iter().enumerate() {
        let sender = sender.clone();
        thread::spawn(move || {
            let mut bytes = Vec::new();
            let read = pipe.read_to_end(&mut bytes).map(|_| bytes);
            let _ = sender.send((index, read));
        });
    }
    drop(sender);
    let status = child.wait()?;
    let deadline = Instant::now() + PIPE_CLOSE_WAIT;
    let mut read = [Vec::new(), Vec::new()];
    for _ in 0..read.len() {
        let left = deadline.saturating_duration_since(Instant::now());
        let (index, bytes) = received.recv_timeout(left).map_err(|_| {
            format!(
                "eawf exited with status {status} but its stdout or stderr stayed open \
                 for {} s: a process it started still holds the pipe",
                PIPE_CLOSE_WAIT.as_secs()
            )
        })?;
        read[index] = bytes?;
    }
    let [stdout, stderr] = read;
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// The hub log of `home`, or why it cannot be read, for the message of a
/// failed assertion: a hub started in the background logs only there.
pub(crate) fn hub_log(home: &TestHome) -> String {
    let path = home.roots().hub_home.join("log").join("hub.log");
    match fs::read_to_string(&path) {
        Ok(text) => format!("hub log {}:\n{text}", path.display()),
        Err(error) => format!("no hub log at {}: {error}", path.display()),
    }
}

/// Ends the hub the install started, by the pid of its `hub.json`.
fn stop_hub(home: &TestHome) {
    let pid = fs::read(&home.roots().hub_json)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|record| record["pid"].as_u64());
    if let Some(pid) = pid {
        let _ = eawf_layout::process::command("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[test]
fn hub_install_windows_writes_the_autostart_value_naming_the_records_bin_dir() -> TestResult {
    let home = TestHome::new()?;
    let name = format!("eawf-hub-{}", home.instance());

    let mut command = eawf_layout::process::command(env!("CARGO_BIN_EXE_eawf"));
    let output = output_once_exited(
        home.select(&mut command)
            .args(["hub", "install"])
            .stdin(Stdio::null()),
    );
    let value = read_run_value(RUN_KEY, &name);
    let log = hub_log(&home);
    stop_hub(&home);
    remove_run_value(RUN_KEY, &name)?;
    let output = output?;

    assert_eq!(
        output.status.code(),
        Some(0),
        "{}\n{log}",
        String::from_utf8_lossy(&output.stderr)
    );
    let record: Value =
        serde_json::from_slice(&fs::read(home.roots().hub_home.join("instance.json"))?)?;
    let bin_dir = PathBuf::from(record["bin_dir"].as_str().ok_or("no bin_dir")?);
    let value = value?.ok_or("no autostart value")?;
    assert_eq!(value.binary(), Some(bin_dir.join("eawfd.exe")));
    assert!(
        value
            .data
            .ends_with(&format!("--instance {} --background", home.instance())),
        "{}",
        value.data
    );
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        stdout.contains(&format!("hub {} ready (pid ", home.instance())),
        "{stdout}"
    );
    Ok(())
}
