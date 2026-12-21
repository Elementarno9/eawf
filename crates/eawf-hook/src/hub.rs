//! The hub ping: one `daemon.ping` frame over the instance's endpoint
//! within the hook deadline. The hook links no eawf crate that holds the
//! protocol types, so it speaks this one frame with `serde_json`.
//!
//! On Linux and macOS the hook connects only: the supervisor starts the
//! hub on the first connection. On Windows, which has no such supervisor,
//! the hook starts the hub itself when the autostart value exists.

use std::io::{BufRead as _, BufReader, Read, Write};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::Endpoint;
use serde_json::{Value, json};

use crate::health::{Code, Failure};
use crate::probe::Target;

/// How long the hook waits for the hub, start included.
pub const DEADLINE: Duration = Duration::from_millis(200);

/// The wire protocol this hook speaks; equal to `PROTOCOL` of eawf-model,
/// which the hook cannot link. A hub of another major is refused.
const PROTOCOL: &str = "1.0";

/// Pings the hub of `target` and returns the failure when it does not
/// answer ready or recovering within [`DEADLINE`].
///
/// The exchange runs on its own thread; past the deadline the hook stops
/// waiting, and the thread ends with the process.
///
/// # Errors
///
/// Returns a [`Failure`] of code `hub_unsupervised` when nothing listens
/// and nothing starts the hub, `hub_unreachable` for a missed deadline or
/// a broken connection, `hub_protocol_mismatch` for an answer of another
/// major or shape, and `hub_refused` for an error answer.
pub fn ping(target: &Target) -> Result<(), Failure> {
    let deadline = Instant::now() + DEADLINE;
    let (sender, receiver) = mpsc::channel();
    let target = target.clone();
    thread::spawn(move || {
        // The receiver is gone only when the deadline has passed.
        let _ = sender.send(exchange(&target, deadline));
    });
    receiver.recv_timeout(DEADLINE).unwrap_or_else(|_| {
        Err(failure(
            Code::HubUnreachable,
            "TimedOut",
            format!("no answer within {} ms", DEADLINE.as_millis()),
        ))
    })
}

fn failure(code: Code, error: &str, detail: String) -> Failure {
    Failure {
        hook: "hub",
        code,
        error: error.to_owned(),
        detail,
    }
}

fn exchange(target: &Target, deadline: Instant) -> Result<(), Failure> {
    match &target.roots.endpoint {
        Endpoint::Socket(path) => socket::ping(path, &target.instance),
        Endpoint::Pipe(pipe) => pipe::ping(pipe, target, deadline),
    }
}

/// Writes the ping frame on `stream` and checks the first answer line.
fn ping_over<S: Read + Write>(mut stream: S) -> Result<(), Failure> {
    let broken = |error: std::io::Error| {
        failure(
            Code::HubUnreachable,
            &format!("{:?}", error.kind()),
            error.to_string(),
        )
    };
    let mut frame =
        json!({ "jsonrpc": "2.0", "id": 1, "method": "daemon.ping", "params": {} }).to_string();
    frame.push('\n');
    stream.write_all(frame.as_bytes()).map_err(broken)?;
    let mut answer = String::new();
    if BufReader::new(stream)
        .read_line(&mut answer)
        .map_err(broken)?
        == 0
    {
        return Err(failure(
            Code::HubUnreachable,
            "UnexpectedEof",
            "the hub closed the connection before answering".to_owned(),
        ));
    }
    check_answer(&answer)
}

/// Accepts a ping answer of this protocol major whose state is `ready` or
/// `recovering`.
fn check_answer(line: &str) -> Result<(), Failure> {
    let mismatch = |detail: String| failure(Code::HubProtocolMismatch, "InvalidData", detail);
    let answer: Value = serde_json::from_str(line)
        .map_err(|error| mismatch(format!("the answer is not JSON: {error}")))?;
    if let Some(error) = answer.get("error") {
        let code = error
            .get("code")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        return Err(failure(
            Code::HubRefused,
            "RpcError",
            format!("the hub answered error {code}"),
        ));
    }
    let protocol = answer
        .pointer("/result/protocol")
        .and_then(Value::as_str)
        .ok_or_else(|| mismatch("the answer holds no result.protocol".to_owned()))?;
    if protocol.split('.').next() != PROTOCOL.split('.').next() {
        return Err(mismatch(format!(
            "hub speaks {protocol}, this eawf-hook {PROTOCOL}"
        )));
    }
    match answer.pointer("/result/state").and_then(Value::as_str) {
        Some("ready" | "recovering") => Ok(()),
        _ => Err(mismatch(
            "the answer holds no known result.state".to_owned(),
        )),
    }
}

#[cfg(unix)]
mod socket {
    use std::io::ErrorKind;
    use std::path::Path;

    use eawf_layout::{Instance, SocketConnectError};

    use super::{failure, ping_over};
    use crate::health::{Code, Failure};

    /// Connects to the socket of `instance` at `path` and pings. A missing
    /// socket or one nobody listens on means no supervisor holds it; a
    /// short-root socket folder not private to this user is never used.
    pub fn ping(path: &Path, instance: &Instance) -> Result<(), Failure> {
        let stream = eawf_layout::connect_socket(path).map_err(|error| {
            let detail = format!("hub socket of instance {}: {error}", instance.as_str());
            let SocketConnectError::Connect(error) = error else {
                return failure(Code::HubUnreachable, "PermissionDenied", detail);
            };
            let kind = error.kind();
            let code = if matches!(kind, ErrorKind::NotFound | ErrorKind::ConnectionRefused) {
                Code::HubUnsupervised
            } else {
                Code::HubUnreachable
            };
            failure(code, &format!("{kind:?}"), detail)
        })?;
        ping_over(stream)
    }
}

#[cfg(not(unix))]
mod socket {
    use std::path::Path;

    use eawf_layout::Instance;

    use super::failure;
    use crate::health::{Code, Failure};

    /// A socket endpoint exists only on Unix.
    pub fn ping(path: &Path, instance: &Instance) -> Result<(), Failure> {
        let detail = format!(
            "no socket client for {} of instance {}",
            path.display(),
            instance.as_str()
        );
        Err(failure(Code::HubUnreachable, "Unsupported", detail))
    }
}

#[cfg(windows)]
mod pipe {
    use std::fs::{self, OpenOptions};
    use std::io;
    use std::os::windows::process::CommandExt as _;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;
    use std::thread;
    use std::time::{Duration, Instant};

    use eawf_layout::{Instance, Pipe, process};
    use serde_json::Value;

    use super::{failure, ping_over};
    use crate::health::{Code, Failure};
    use crate::probe::{INSTANCE_FILE, Target};

    /// The folder every named pipe of the machine is listed in.
    const PIPE_ROOT: &str = r"\\.\pipe\";

    /// The start of a string user SID, which ends every hub pipe name.
    const SID_START: &str = "S-1-";

    /// The current user's logon entries, where `eawf hub install` writes
    /// the autostart value.
    const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

    /// The pause between two looks for the pipe while the hub starts.
    const START_POLL: Duration = Duration::from_millis(5);

    /// `ERROR_PIPE_BUSY`: every pipe instance is in use for a moment.
    const ERROR_PIPE_BUSY: i32 = 231;

    /// `ERROR_ACCESS_DENIED`: what `CreateProcess` returns when the job
    /// object of the caller forbids breakaway.
    const ERROR_ACCESS_DENIED: i32 = 5;

    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    /// Pings the instance's pipe, starting the hub first when no pipe
    /// exists and the autostart value does.
    ///
    /// The standard library cannot read the token's SID, so the pipe is
    /// found by listing the pipes for the instance's name followed by a
    /// SID; the hub refuses a client of another user.
    pub fn ping(pipe: &Pipe, target: &Target, deadline: Instant) -> Result<(), Failure> {
        let name = match find(pipe) {
            Some(name) => name,
            None => {
                if !autostart_present(&target.instance) {
                    return Err(failure(
                        Code::HubUnsupervised,
                        "NotFound",
                        "no hub pipe and no autostart value".to_owned(),
                    ));
                }
                let eawfd = installed_eawfd(&target.roots.hub_home)?;
                start_hub(&eawfd, &target.instance).map_err(|error| {
                    failure(
                        Code::HubUnreachable,
                        &format!("{:?}", error.kind()),
                        error.to_string(),
                    )
                })?;
                wait_for(pipe, deadline)?
            }
        };
        loop {
            match OpenOptions::new().read(true).write(true).open(&name) {
                Ok(file) => return ping_over(file),
                Err(error)
                    if error.raw_os_error() == Some(ERROR_PIPE_BUSY)
                        && Instant::now() < deadline =>
                {
                    thread::sleep(START_POLL);
                }
                Err(error) => {
                    return Err(failure(
                        Code::HubUnreachable,
                        &format!("{:?}", error.kind()),
                        error.to_string(),
                    ));
                }
            }
        }
    }

    /// The full name of a listed pipe of the instance, if one exists.
    fn find(pipe: &Pipe) -> Option<PathBuf> {
        let full = pipe.name("");
        let prefix = full.strip_prefix(PIPE_ROOT)?;
        fs::read_dir(PIPE_ROOT).ok()?.find_map(|entry| {
            let name = entry.ok()?.file_name();
            let rest = name.to_str()?.strip_prefix(prefix)?;
            rest.starts_with(SID_START)
                .then(|| Path::new(PIPE_ROOT).join(&name))
        })
    }

    /// Looks for the pipe until `deadline`.
    fn wait_for(pipe: &Pipe, deadline: Instant) -> Result<PathBuf, Failure> {
        while Instant::now() < deadline {
            if let Some(name) = find(pipe) {
                return Ok(name);
            }
            thread::sleep(START_POLL);
        }
        Err(failure(
            Code::HubUnreachable,
            "TimedOut",
            "the started hub opened no pipe within the deadline".to_owned(),
        ))
    }

    /// Whether the autostart value of `instance` exists, asked of
    /// `reg.exe` by its full path so no `PATH` lookup takes place.
    fn autostart_present(instance: &Instance) -> bool {
        let Some(root) = std::env::var_os("SystemRoot") else {
            return false;
        };
        let value = match instance.as_str() {
            "default" => "eawf-hub".to_owned(),
            other => format!("eawf-hub-{other}"),
        };
        process::command(Path::new(&root).join("System32").join("reg.exe"))
            .args(["query", RUN_KEY, "/v", &value])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    /// The `eawfd.exe` in the `bin_dir` of the instance's install record.
    fn installed_eawfd(hub_home: &Path) -> Result<PathBuf, Failure> {
        let unreadable = |detail: String| failure(Code::HubUnsupervised, "NotFound", detail);
        let bytes = fs::read(hub_home.join(INSTANCE_FILE))
            .map_err(|error| unreadable(format!("no install record: {error}")))?;
        let record: Value = serde_json::from_slice(&bytes)
            .map_err(|error| unreadable(format!("install record: {error}")))?;
        let bin_dir = record
            .get("bin_dir")
            .and_then(Value::as_str)
            .ok_or_else(|| unreadable("the install record names no bin_dir".to_owned()))?;
        Ok(Path::new(bin_dir).join("eawfd.exe"))
    }

    /// Starts `eawfd --instance <instance> --background` outside the
    /// caller's console, process group and job object, so the hub outlives
    /// the host session; when the job forbids breakaway, starts it inside
    /// the job. Two hooks may start at once: the loser fails to bind and
    /// exits 0.
    ///
    /// The flags replace the no-window flag the builder sets, which they
    /// include.
    fn start_hub(eawfd: &Path, instance: &Instance) -> io::Result<()> {
        let spawn = |flags: u32| {
            process::command(eawfd)
                .args(["--instance", instance.as_str(), "--background"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(flags)
                .spawn()
                .map(drop)
        };
        let detached = DETACHED_PROCESS | CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP;
        match spawn(detached | CREATE_BREAKAWAY_FROM_JOB) {
            Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED) => spawn(detached),
            started => started,
        }
    }
}

#[cfg(not(windows))]
mod pipe {
    use std::time::Instant;

    use eawf_layout::Pipe;

    use super::failure;
    use crate::health::{Code, Failure};
    use crate::probe::Target;

    /// A named pipe endpoint exists only on Windows.
    pub fn ping(_pipe: &Pipe, _target: &Target, _deadline: Instant) -> Result<(), Failure> {
        Err(failure(
            Code::HubUnreachable,
            "Unsupported",
            "no pipe client on this system".to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{PROTOCOL, check_answer};
    use crate::health::Code;
    use crate::probe::tests::{const_value, workspace_source};

    #[test]
    fn protocol_equals_the_one_the_hook_cannot_import() -> std::io::Result<()> {
        let protocol = workspace_source("eawf-model/src/protocol.rs")?;
        assert_eq!(
            Some(PROTOCOL.to_owned()),
            const_value(&protocol, "PROTOCOL")
        );
        Ok(())
    }

    #[test]
    fn check_answer_takes_ready_and_recovering_of_the_same_major() {
        for line in [
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocol":"1.0","state":"ready"}}"#,
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocol":"1.7","state":"recovering"}}"#,
        ] {
            assert_eq!(check_answer(line), Ok(()), "{line}");
        }
    }

    #[test]
    fn check_answer_refuses_another_major_shape_or_an_error() {
        let code = |line: &str| check_answer(line).map_err(|failure| failure.code);
        assert_eq!(
            code(r#"{"result":{"protocol":"2.0","state":"ready"}}"#),
            Err(Code::HubProtocolMismatch)
        );
        assert_eq!(
            code(r#"{"result":{"protocol":"10.0","state":"ready"}}"#),
            Err(Code::HubProtocolMismatch)
        );
        assert_eq!(
            code(r#"{"result":{"state":"ready"}}"#),
            Err(Code::HubProtocolMismatch)
        );
        assert_eq!(
            code(r#"{"result":{"protocol":"1.0","state":"starting"}}"#),
            Err(Code::HubProtocolMismatch)
        );
        assert_eq!(code("not json"), Err(Code::HubProtocolMismatch));
        assert_eq!(code(""), Err(Code::HubProtocolMismatch));
        assert_eq!(
            code(r#"{"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"unauthorized"}}"#),
            Err(Code::HubRefused)
        );
    }
}
