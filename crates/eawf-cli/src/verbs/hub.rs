//! `eawf hub`: install, run, inspect and stop the hub of the selected
//! instance.
//!
//! No verb starts the hub on Linux and macOS: the supervisor listens on
//! the hub socket and starts the hub on the first connection to it. A verb
//! that must not start the hub, such as `hub stop`, learns whether one
//! runs from the lock the hub holds on its `hub.json`, on Windows from its
//! named pipe, and connects only when it does. Windows has no supervisor
//! that starts a process on the first connection to a named pipe, so
//! there `hub install` and `hub restart` start the hub themselves.

use std::fs;
#[cfg(unix)]
use std::fs::{File, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use clap::{Args, Subcommand};
use eawf_cli::decode::Answer;
use eawf_layout::{Endpoint, INSTANCE_FILE, UserRoots};
#[cfg(unix)]
use eawf_layout::{SocketAccess, User};
use eawf_model::error::{ErrorCode, ExitCode as Exit};
use eawf_model::format::{FORMAT_READ_MIN, FORMAT_WRITE};
use eawf_model::hub_control::{HubDrainParams, ShutdownParams};
use eawf_model::protocol::{HubState, PROTOCOL, PingParams, StatusParams};
use eawf_platform::supervisor::HubService;
use serde_json::{Value, json};

use super::{DEV5, Invocation, VERSION, word_not_built};
use crate::cli::{print_envelope, print_text};
use crate::hub_call::{self, Hub, Retry};
use crate::usage::{Failure, UsageError};

/// The verbs of `eawf hub`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Write and start the supervisor units of the selected instance.
    Install,
    /// Run the hub in the foreground.
    Run,
    /// Print the hub's status.
    Status,
    /// Stop the hub.
    Stop(Stop),
    /// Restart the hub through its supervisor.
    Restart,
    /// Print the hub's log.
    Logs(Logs),
    /// Check that the hub answers.
    Ping,
}

/// Arguments of `eawf hub logs`.
#[derive(Debug, Args)]
pub struct Logs {
    /// Print only this many last lines.
    #[arg(long, value_name = "N")]
    pub tail: Option<u32>,
}

/// Arguments of `eawf hub stop`.
#[derive(Debug, Args)]
pub struct Stop {
    /// The idempotency key of the shutdown.
    #[command(flatten)]
    pub retry: Retry,
}

/// The hub log below the hub home.
const LOG_FILE: [&str; 2] = ["log", "hub.log"];

/// How long a verb waits for a drained or shut-down hub to exit, and on
/// Windows for a started hub to listen.
const HUB_WAIT: Duration = Duration::from_secs(30);

/// The pause between two looks at the hub or the supervisor.
const POLL: Duration = Duration::from_millis(20);

/// The selected instance and its roots: the hub home, `hub.json` and
/// the endpoint among them.
#[derive(Debug)]
struct Target {
    instance: String,
    roots: UserRoots,
}

impl Target {
    fn of(invocation: &Invocation) -> Result<Self, Failure> {
        let (instance, roots) = hub_call::instance(invocation)?;
        Ok(Self { instance, roots })
    }
}

fn usage(message: String, remediation: &str) -> Failure {
    Failure::Usage(UsageError {
        message,
        entity_ref: None,
        remediation: remediation.to_owned(),
    })
}

/// Prints one refusal of `code` and returns the failure that exits with
/// its status.
fn refuse(invocation: &Invocation, code: ErrorCode, message: String, remediation: &str) -> Failure {
    hub_call::refuse(
        invocation,
        vec![hub_call::refusal(code, message, None, remediation)],
    )
}

/// The fields of the install record a verb reads.
#[derive(Debug)]
struct Record {
    bin_dir: Option<PathBuf>,
}

/// Reads the install record in `hub_home`; `None` when there is none.
fn recorded(hub_home: &Path) -> io::Result<Option<Record>> {
    let bytes = match fs::read(hub_home.join(INSTANCE_FILE)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let record: Value = serde_json::from_slice(&bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let text = |field: &str| record.get(field).and_then(Value::as_str).map(str::to_owned);
    Ok(Some(Record {
        bin_dir: text("bin_dir").map(PathBuf::from),
    }))
}

/// Returns the folder of the instance's binaries: the install record's
/// `bin_dir`, else the folder of the running `eawf`, where the package
/// install placed all three binaries.
fn bin_dir(target: &Target) -> Result<PathBuf, Failure> {
    let record = recorded(&target.roots.hub_home).map_err(|error| {
        usage(
            format!(
                "cannot read the install record of {}: {error}",
                target.instance.as_str()
            ),
            "run eawf hub install",
        )
    })?;
    match record.and_then(|record| record.bin_dir) {
        Some(bin_dir) => Ok(bin_dir),
        None => running_dir(),
    }
}

/// Returns the folder of the running `eawf`.
fn running_dir() -> Result<PathBuf, Failure> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .ok_or_else(|| Failure::Defect("the running eawf has no folder".to_owned()))
}

/// Rewrites the install record of `target` naming `bin_dir`, through a
/// temporary file renamed into place.
fn write_record(target: &Target, bin_dir: &Path) -> io::Result<()> {
    let protocol: u32 = PROTOCOL
        .split_once('.')
        .and_then(|(major, _)| major.parse().ok())
        .ok_or_else(|| io::Error::other(format!("protocol {PROTOCOL} has no major")))?;
    let record = json!({
        "instance": target.instance.as_str(),
        "version": VERSION,
        "bin_dir": bin_dir,
        "store_format": { "read_min": FORMAT_READ_MIN, "write": FORMAT_WRITE },
        "protocol": protocol,
        "installed_at": utc_now()?,
    });
    let mut text = serde_json::to_string_pretty(&record).map_err(io::Error::other)?;
    text.push('\n');
    let home = &target.roots.hub_home;
    fs::create_dir_all(home)?;
    let partial = home.join(format!(".{INSTANCE_FILE}.partial"));
    fs::write(&partial, text)?;
    fs::rename(&partial, home.join(INSTANCE_FILE))
}

/// Returns the current time as RFC 3339 in UTC, to the second.
fn utc_now() -> io::Result<String> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    Ok(eawf_layout::civil::rfc3339_seconds(seconds))
}

/// Whether a hub of the instance runs: a hub holds the lock on its
/// `hub.json` for its whole life. Taking a look at the lock connects to
/// nothing, so it never makes the supervisor start a hub. A hub starting
/// in the instant the look holds the shared lock finds it taken and exits
/// as a second hub; its supervisor starts it again on the next connection.
///
/// # Errors
///
/// Returns the operating system error when `hub.json` exists but cannot be
/// opened or locked.
#[cfg(unix)]
fn running(roots: &UserRoots) -> io::Result<bool> {
    let file = match File::open(&roots.hub_json) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// Whether a hub of the instance runs. A Windows hub takes no lock on its
/// `hub.json`: the first instance of its named pipe is its single-instance
/// claim, so a hub runs while the pipe exists. Waiting for the pipe
/// connects to nothing. A socket endpoint, which `EAWF_HOME` selects, has
/// no Windows listener, so no hub runs there.
///
/// # Errors
///
/// Returns the operating system error when the user's SID cannot be read.
#[cfg(windows)]
fn running(roots: &UserRoots) -> io::Result<bool> {
    let Endpoint::Pipe(pipe) = &roots.endpoint else {
        return Ok(false);
    };
    let name = pipe.name(&eawf_platform::sid::current_user_sid()?);
    // A wait that times out or finds every instance busy still found the
    // pipe.
    Ok(match eawf_platform::pipe::wait(&name, POLL) {
        Ok(()) => true,
        Err(error) => error.kind() != io::ErrorKind::NotFound,
    })
}

/// Waits up to [`HUB_WAIT`] for the hub of `target` to exit.
fn wait_stopped(target: &Target, invocation: &Invocation) -> Result<(), Failure> {
    let deadline = Instant::now() + HUB_WAIT;
    while is_running(target, invocation)? {
        if Instant::now() >= deadline {
            return Err(refuse(
                invocation,
                ErrorCode::HubUnreachable,
                format!("hub {} did not exit within 30 s", target.instance.as_str()),
                "run eawf hub logs",
            ));
        }
        thread::sleep(POLL);
    }
    Ok(())
}

fn is_running(target: &Target, invocation: &Invocation) -> Result<bool, Failure> {
    running(&target.roots).map_err(|error| {
        refuse(
            invocation,
            ErrorCode::HubUnreachable,
            format!("cannot read {}: {error}", target.roots.hub_json.display()),
            "run eawf hub logs",
        )
    })
}

/// Runs `eawf hub` and its verbs.
///
/// # Errors
///
/// Returns the failure each verb documents: a usage error for an instance
/// that cannot be selected, and [`Failure::Exit`] with the status of a
/// refusal already printed.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let target = Target::of(invocation)?;
    match command {
        Command::Install => install(&target, invocation),
        Command::Run => run(&target),
        Command::Status => status(&target, invocation),
        Command::Stop(Stop { retry }) => stop(&target, invocation, retry),
        Command::Restart => restart(&target, invocation),
        Command::Logs(Logs { tail: Some(_) }) => {
            Err(word_not_built(invocation, "--tail", DEV5).into())
        }
        Command::Logs(Logs { tail: None }) => logs(&target),
        Command::Ping => ping(&target, invocation),
    }
}

/// `hub install`: checks the socket folder as the hub binds it, then
/// rewrites the install record naming the folder of the running `eawf` as
/// `bin_dir`, drains a running hub, writes the supervisor's units and has
/// the supervisor take them, so the next connection starts the binary of
/// `bin_dir`. The binaries are in place already: the package install puts
/// them beside `eawf`.
///
/// The folder check runs first because the supervisor, not the hub, binds
/// the socket on Linux and macOS: a short-root folder another user made,
/// or one open to others, is refused before any record or unit is
/// written, and a missing one is made private for the supervisor.
fn install(target: &Target, invocation: &Invocation) -> Result<(), Failure> {
    #[cfg(unix)]
    if let Endpoint::Socket(socket) = &target.roots.endpoint {
        eawf_layout::private_socket_folder(socket, SocketAccess::Bind).map_err(|error| {
            refuse(
                invocation,
                ErrorCode::HubUnsupervised,
                error.to_string(),
                "remove the folder, or give it to this user with mode 0700",
            )
        })?;
    }
    let bin_dir = running_dir()?;
    write_record(target, &bin_dir).map_err(|error| {
        refuse(
            invocation,
            ErrorCode::HubUnsupervised,
            format!("cannot write the install record: {error}"),
            "check the hub home's permissions",
        )
    })?;
    supervise(target, invocation, &bin_dir)
}

/// `hub restart`: drains a running hub, renders the units again from the
/// install record and has the supervisor reload them.
fn restart(target: &Target, invocation: &Invocation) -> Result<(), Failure> {
    let bin_dir = bin_dir(target)?;
    supervise(target, invocation, &bin_dir)
}

/// Drains a running hub and waits for it to exit, then writes the units
/// naming the `eawfd` of `bin_dir` and has the supervisor take them.
fn supervise(target: &Target, invocation: &Invocation, bin_dir: &Path) -> Result<(), Failure> {
    let drained = is_running(target, invocation)?;
    if drained {
        Hub::connect(invocation)?.ask("hub.drain", &HubDrainParams { now: false })?;
        wait_stopped(target, invocation)?;
    }
    let socket = match &target.roots.endpoint {
        Endpoint::Socket(path) => path.clone(),
        // The autostart value names no socket; the units take any
        // absolute path.
        Endpoint::Pipe(_) => target.roots.hub_home.clone(),
    };
    let service = HubService::new(target.instance.as_str(), bin_dir, &socket).map_err(|error| {
        refuse(
            invocation,
            ErrorCode::HubUnsupervised,
            format!("cannot render the supervisor units: {error}"),
            "install eawf under a path without control characters",
        )
    })?;
    let activated = activate(target, &service).map_err(|error| {
        refuse(
            invocation,
            ErrorCode::HubUnsupervised,
            error.message,
            &error.remediation,
        )
    })?;
    let instance = target.instance.as_str();
    if invocation.json {
        let result = json!({
            "instance": instance,
            "bin_dir": bin_dir,
            "drained": drained,
            "units": activated.units,
            "started_pid": activated.started,
        });
        return print_envelope(&invocation.verb, result);
    }
    let mut text = String::new();
    if drained {
        text.push_str(&format!("hub {instance} drained\n"));
    }
    for unit in &activated.units {
        text.push_str(&format!("wrote {unit}\n"));
    }
    text.push_str(&match activated.started {
        Some(pid) => format!("hub {instance} ready (pid {pid})\n"),
        None => format!("hub {instance} supervised; it starts on the first connection\n"),
    });
    print_text(&text);
    Ok(())
}

/// Why the supervisor could not take the units.
#[derive(Debug)]
struct Unsupervised {
    message: String,
    remediation: String,
}

/// What the supervisor took.
#[derive(Debug)]
struct Activated {
    /// The unit files written, or the autostart value.
    units: Vec<String>,
    /// The pid of the hub started; `None` where the supervisor starts it
    /// on the first connection.
    started: Option<u32>,
}

/// Writes the units of `service` and has the system's supervisor take
/// them.
#[cfg(unix)]
fn activate(_target: &Target, service: &HubService) -> Result<Activated, Unsupervised> {
    let user = User::host().map_err(|error| Unsupervised {
        message: error.to_string(),
        remediation: "set HOME".to_owned(),
    })?;
    Ok(Activated {
        units: Supervisor::host(&user).install(service)?,
        started: None,
    })
}

/// Writes the autostart value of `service`, starts the hub by the start
/// path and waits until it listens.
#[cfg(windows)]
fn activate(target: &Target, service: &HubService) -> Result<Activated, Unsupervised> {
    windows::install(target, service)
}

/// The service manager that starts the hub on Linux or macOS, and the
/// program that drives it.
#[cfg(unix)]
#[derive(Debug)]
struct Supervisor {
    manager: Manager,
    /// `systemctl` or `launchctl`, looked up on `PATH`.
    program: PathBuf,
}

#[cfg(unix)]
#[derive(Debug)]
enum Manager {
    /// The systemd user manager, which reads its units from `folder`.
    Systemd { folder: PathBuf },
    /// launchd, which reads agents from `folder` and runs them in
    /// `domain`, `gui/<uid>`.
    Launchd { folder: PathBuf, domain: String },
}

/// How long `hub restart` on macOS waits for launchd to unload the old
/// agent before it loads the new one.
#[cfg(unix)]
const UNLOAD_WAIT: Duration = Duration::from_secs(10);

#[cfg(unix)]
impl Supervisor {
    /// The supervisor of this system for `user`: launchd's per-user domain
    /// with `~/Library/LaunchAgents` on macOS, else the systemd user
    /// manager with `${XDG_CONFIG_HOME:-~/.config}/systemd/user`.
    fn host(user: &User) -> Self {
        if cfg!(target_os = "macos") {
            Self {
                manager: Manager::Launchd {
                    folder: user.home.join("Library").join("LaunchAgents"),
                    domain: format!("gui/{}", eawf_platform::process::effective_uid()),
                },
                program: PathBuf::from("launchctl"),
            }
        } else {
            let config = std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .unwrap_or_else(|| user.home.join(".config"));
            Self {
                manager: Manager::Systemd {
                    folder: config.join("systemd").join("user"),
                },
                program: PathBuf::from("systemctl"),
            }
        }
    }

    /// Writes the units of `service` and has the manager take them: systemd
    /// reloads its units and enables and starts the socket unit; launchd
    /// unloads the old agent, waits until it reports it gone, and loads
    /// the new one. Neither starts the hub.
    fn install(&self, service: &HubService) -> Result<Vec<String>, Unsupervised> {
        let (folder, units) = match &self.manager {
            Manager::Systemd { folder } => (folder, service.systemd_units().to_vec()),
            Manager::Launchd { folder, .. } => (folder, vec![service.launchd_agent()]),
        };
        eawf_platform::supervisor::write_units(folder, &units).map_err(|error| Unsupervised {
            message: format!("cannot write the units into {}: {error}", folder.display()),
            remediation: format!("check the permissions of {}", folder.display()),
        })?;
        let written = units
            .iter()
            .map(|unit| folder.join(&unit.name).display().to_string())
            .collect();
        match &self.manager {
            Manager::Systemd { .. } => {
                self.run(&["--user", "daemon-reload"])?;
                let socket = units.first().map_or("", |unit| unit.name.as_str());
                self.run(&["--user", "enable", "--now", socket])?;
            }
            Manager::Launchd { folder, domain } => {
                let agent = units.first().map_or("", |unit| unit.name.as_str());
                let label = agent.strip_suffix(".plist").unwrap_or(agent);
                let loaded = format!("{domain}/{label}");
                // Unloading an agent that is not loaded fails; either way
                // it is gone once `print` stops finding it.
                let _ = self.status(&["bootout", &loaded]);
                let deadline = Instant::now() + UNLOAD_WAIT;
                while self.status(&["print", &loaded])? {
                    if Instant::now() >= deadline {
                        return Err(Unsupervised {
                            message: format!("launchd still holds {label} after 10 s"),
                            remediation: format!("run launchctl bootout {loaded}"),
                        });
                    }
                    thread::sleep(POLL);
                }
                let plist = folder.join(agent).display().to_string();
                self.run(&["bootstrap", domain, &plist])?;
            }
        }
        Ok(written)
    }

    /// Runs the program with `args` and returns whether it exited 0.
    fn status(&self, args: &[&str]) -> Result<bool, Unsupervised> {
        let output = self.output(args)?;
        Ok(output.status.success())
    }

    /// Runs the program with `args` and refuses a status other than 0 with
    /// what the program printed on stderr.
    fn run(&self, args: &[&str]) -> Result<(), Unsupervised> {
        let output = self.output(args)?;
        if output.status.success() {
            return Ok(());
        }
        Err(Unsupervised {
            message: format!(
                "{} {} exited with {}: {}",
                self.program.display(),
                args.join(" "),
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
            remediation: format!("run {} {} by hand", self.program.display(), args.join(" ")),
        })
    }

    fn output(&self, args: &[&str]) -> Result<std::process::Output, Unsupervised> {
        eawf_layout::process::command(&self.program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| Unsupervised {
                message: format!("cannot run {}: {error}", self.program.display()),
                remediation: format!("install {} or put it on PATH", self.program.display()),
            })
    }
}

#[cfg(windows)]
mod windows {
    use std::os::windows::process::CommandExt as _;
    use std::process::Stdio;
    use std::thread;
    use std::time::Instant;

    use eawf_platform::supervisor::{HubService, RUN_KEY, write_run_value};
    use eawf_platform::windows::inherit::StdStreamsUninherited;

    use super::{Activated, HUB_WAIT, POLL, Target, Unsupervised, running};

    /// The start path's flags: no console, its own process group, and
    /// outside the starting process's job, so the hub outlives a host
    /// session that kills its job's members when it ends.
    const DETACHED: u32 = 0x0000_0008 | 0x0800_0000 | 0x0000_0200;

    /// `CREATE_BREAKAWAY_FROM_JOB`, refused by a job that forbids it.
    const BREAKAWAY: u32 = 0x0100_0000;

    /// Writes the autostart value, starts `eawfd.exe --background` and
    /// waits up to 30 s until the hub's pipe exists and the hub has
    /// written its `hub.json`, which it does right after it binds the
    /// pipe. On timeout the message says whether `eawfd` exited and with
    /// what status, since a background hub writes its boot errors nowhere
    /// else.
    pub(super) fn install(
        target: &Target,
        service: &HubService,
    ) -> Result<Activated, Unsupervised> {
        let value = service.run_value();
        write_run_value(RUN_KEY, &value).map_err(|error| Unsupervised {
            message: format!("cannot write the autostart value {}: {error}", value.name),
            remediation: format!("check write access to HKCU\\{RUN_KEY}"),
        })?;
        // The hub outlives this process; a copy of a pipe eawf's caller
        // reads would keep that pipe open until the hub ends.
        let start = |flags: u32| {
            let _streams = StdStreamsUninherited::hold()?;
            eawf_layout::process::command(service.eawfd_exe())
                .args(["--instance", target.instance.as_str(), "--background"])
                .creation_flags(flags)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
        };
        let mut child = start(DETACHED | BREAKAWAY)
            .or_else(|_| start(DETACHED))
            .map_err(|error| Unsupervised {
                message: format!("cannot start {}: {error}", service.eawfd_exe().display()),
                remediation: "run eawf hub logs".to_owned(),
            })?;
        let deadline = Instant::now() + HUB_WAIT;
        loop {
            if running(&target.roots).unwrap_or(false) && target.roots.hub_json.is_file() {
                break;
            }
            if Instant::now() >= deadline {
                let started = match child.try_wait() {
                    Ok(Some(status)) => format!("eawfd exited with {status}"),
                    Ok(None) => format!("eawfd (pid {}) still runs", child.id()),
                    Err(error) => format!("cannot read the state of eawfd: {error}"),
                };
                return Err(Unsupervised {
                    message: format!("hub did not become ready in 30 s: {started}"),
                    remediation: "run eawf hub logs".to_owned(),
                });
            }
            thread::sleep(POLL);
        }
        Ok(Activated {
            units: vec![format!("HKCU\\{RUN_KEY}\\{}", value.name)],
            started: Some(child.id()),
        })
    }
}

/// `hub run`: runs `eawfd hub run --foreground` of `bin_dir` and exits
/// when it does; the hub's own lines on stderr say why it stopped.
fn run(target: &Target) -> Result<(), Failure> {
    let eawfd = bin_dir(target)?.join(format!("eawfd{}", std::env::consts::EXE_SUFFIX));
    let status = eawf_layout::process::command(&eawfd)
        .args([
            "--instance",
            target.instance.as_str(),
            "hub",
            "run",
            "--foreground",
        ])
        .status()
        .map_err(|error| {
            usage(
                format!("cannot start {}: {error}", eawfd.display()),
                "run eawf hub install",
            )
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(Failure::Exit(Exit::InternalError))
    }
}

/// `hub status`: the hub's pid, version, protocol and uptime.
fn status(target: &Target, invocation: &Invocation) -> Result<(), Failure> {
    let params = StatusParams { cwd: None };
    Hub::connect(invocation)?.finish("daemon.status", &params, |answer, out| {
        let Answer::Status(status) = answer else {
            return Ok(());
        };
        writeln!(
            out,
            "hub {} pid {} version {} protocol {} up {:.0} s",
            target.instance.as_str(),
            status.pid,
            status.version,
            status.protocol_version,
            status.uptime_seconds
        )
    })
}

/// `hub ping`: whether the hub answers, and whether it is ready.
fn ping(target: &Target, invocation: &Invocation) -> Result<(), Failure> {
    Hub::connect(invocation)?.finish("daemon.ping", &PingParams {}, |answer, out| {
        let Answer::Ping(ping) = answer else {
            return Ok(());
        };
        let state = match ping.state {
            HubState::Ready => "ready",
            HubState::Recovering => "recovering",
        };
        writeln!(
            out,
            "hub {} {state} protocol {}",
            target.instance.as_str(),
            ping.protocol
        )
    })
}

/// `hub stop`: shuts a running hub down and waits for it to exit. A hub
/// that does not run is left alone: nothing is sent, so no supervisor
/// starts one.
fn stop(target: &Target, invocation: &Invocation, retry: Retry) -> Result<(), Failure> {
    let instance = target.instance.as_str();
    if !is_running(target, invocation)? {
        if invocation.json {
            return print_envelope(
                &invocation.verb,
                json!({ "instance": instance, "running": false }),
            );
        }
        print_text(&format!("hub {instance} is not running\n"));
        return Ok(());
    }
    let params = ShutdownParams {
        idempotency_key: hub_call::idempotency_key(invocation, retry.idempotency_key),
    };
    let answer = Hub::connect(invocation)?.ask("daemon.shutdown", &params)?;
    wait_stopped(target, invocation)?;
    if invocation.json {
        return print_envelope(&invocation.verb, answer);
    }
    print_text(&format!("hub {instance} stopped\n"));
    Ok(())
}

/// `hub logs`: prints the hub's current log file.
fn logs(target: &Target) -> Result<(), Failure> {
    let path = LOG_FILE
        .iter()
        .fold(target.roots.hub_home.clone(), |path, part| path.join(part));
    match fs::read(&path) {
        Ok(bytes) => {
            // A closed stdout, such as a pipe to `head`, ends the output.
            let _ = io::stdout().write_all(&bytes);
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(usage(
            format!("hub {} has written no log", target.instance.as_str()),
            "run eawf hub status",
        )),
        Err(error) => Err(Failure::Defect(format!(
            "cannot read {}: {error}",
            path.display()
        ))),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::Path;

    use eawf_platform::supervisor::HubService;

    use super::{Manager, Supervisor};

    /// A fake `launchctl` that logs every call and reports the agent
    /// loaded to the first two `print` calls after `bootout`.
    const FAKE_LAUNCHCTL: &str = r#"#!/bin/sh
dir=$(dirname "$0")
echo "$*" >> "$dir/calls"
case "$1" in
  print)
    n=$(cat "$dir/prints" 2>/dev/null || echo 0)
    n=$((n + 1))
    echo "$n" > "$dir/prints"
    [ "$n" -le 2 ] && exit 0
    exit 113 ;;
esac
exit 0
"#;

    #[test]
    fn hub_verbs_restart_on_macos_loads_the_agent_only_after_launchd_unloads_it()
    -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let tool = dir.path().join("launchctl");
        fs::write(&tool, FAKE_LAUNCHCTL)?;
        fs::set_permissions(&tool, fs::Permissions::from_mode(0o755))?;
        let agents = dir.path().join("LaunchAgents");
        let supervisor = Supervisor {
            manager: Manager::Launchd {
                folder: agents.clone(),
                domain: "gui/501".to_owned(),
            },
            program: tool,
        };
        let service = HubService::new(
            "test-0001",
            Path::new("/opt/eawf/bin"),
            Path::new("/tmp/eawf-run/test-0001/hub.sock"),
        )?;

        let written = supervisor
            .install(&service)
            .map_err(|error| error.message)?;

        let plist = agents.join("dev.eawf.hub.test-0001.plist");
        assert_eq!(written, [plist.display().to_string()]);
        assert!(fs::read_to_string(&plist)?.contains("<string>/opt/eawf/bin/eawfd</string>"));
        let target = "gui/501/dev.eawf.hub.test-0001";
        let calls = fs::read_to_string(dir.path().join("calls"))?;
        assert_eq!(
            calls.lines().collect::<Vec<_>>(),
            [
                format!("bootout {target}"),
                format!("print {target}"),
                format!("print {target}"),
                format!("print {target}"),
                format!("bootstrap gui/501 {}", plist.display()),
            ]
        );
        Ok(())
    }
}
