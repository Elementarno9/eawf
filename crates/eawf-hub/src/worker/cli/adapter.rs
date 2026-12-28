//! Adapting the `claude -p` stream onto the worker protocol.
//!
//! The hub starts the unmodified Claude Code program as `claude -p` with
//! stream-json on both standard streams and speaks the worker protocol on
//! the other side, so the supervisor reads a `cli` Run like any other
//! worker: `system/init` and the first assistant message give the hello,
//! with the login `claude auth status` named before launch; every output
//! line is forwarded whole as an event; the `structured_output` of the
//! `result` line becomes the report. A steer becomes a user line on the
//! program's input, an interrupt an `interrupt` control request, and a
//! cancel closes the input, then sends SIGTERM to a program still running
//! after [`TERM_GRACE`]. The program's output is untrusted: each line is
//! read by a closed model of the line kinds the certified version writes.

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use eawf_jail::env::HubEnv;
use eawf_jail::{Backend, Confinement};
use eawf_model::keys::RunKey;
use eawf_model::worker::{
    AgentReport, AuthSource, CacheTtl, Hello, HubControl, HubToWorker, ReportMessage,
    SteerPriority, WorkerEvent, WorkerToHub,
};
use eawf_store::record::LoginAuth;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, BufReader,
    DuplexStream, Lines, ReadHalf, WriteHalf,
};
use tokio::time::Instant;

use crate::route::Launch;
use crate::worker::cli::argv::{self, CommandLineTooLong, Invocation, TurnKind};
use crate::worker::cli::certify;
use crate::worker::cli::permission::{self, Asked, Permissions};
use crate::worker::report_schema;
use crate::worker::supervise::{DriverNotCertified, WorkerProgram};

/// The name `providers.claude.driver` gives this driver.
const DRIVER: &str = "cli";

/// The file name of the Claude Code program.
const CLAUDE: &str = if cfg!(windows) {
    "claude.exe"
} else {
    "claude"
};

/// The worker protocol version the session speaks.
const WORKER_PROTOCOL: &str = "1.0";

/// The bytes the pipe between a session and the supervisor buffers.
const PIPE_BYTES: usize = 64 << 10;

/// How long `claude auth status` may take before the launch is refused.
const STATUS_WAIT: Duration = Duration::from_secs(10);

/// The arguments that make `claude` print how it is signed in.
const STATUS_ARGS: [&str; 2] = ["auth", "status"];

/// The most bytes read of what `claude auth status` prints, a few hundred
/// in practice.
const STATUS_BYTES: u64 = 64 << 10;

/// How long a cancelled program has to exit after its input closes before
/// the hub sends it SIGTERM: half the supervisor's own grace, so a program
/// that handles SIGTERM has the other half to end before the kill.
const TERM_GRACE: Duration = Duration::from_secs(5);

/// The `terminal_reason` values of a turn an interrupt cut off: while the
/// model replied, while a tool ran, and while the stop hooks ran. The same
/// as `CUT_REASONS` of the Agent SDK worker's `steer.ts`.
const CUT_REASONS: [&str; 3] = ["aborted_streaming", "aborted_tools", "stop_hook_prevented"];

/// The `apiKeySource` of `system/init` that names no key. It reads so on a
/// plan login and on an empty home alike, so only another value is read:
/// a key the program bills in place of the plan login.
const NO_KEY: &str = "none";

/// Returns the program that runs a Claude worker as `claude -p`: the
/// [`resolve`]d `claude` of the hub's environment `env`, with no arguments
/// yet, once the certifications file `certifications` holds a passed probe
/// of it. The arguments name the Run's settings file and provider session,
/// so [`command`] builds them once the Run home exists.
///
/// # Errors
///
/// Returns [`DriverNotCertified`] when no `claude` is on that `PATH`, or
/// when no passed probe of it as it is now is recorded; the route then
/// falls back, as for an uncertified runtime.
pub fn launch(env: &HubEnv, certifications: &Path) -> Result<WorkerProgram, DriverNotCertified> {
    let claude = resolve(env)
        .filter(|claude| certify::admits(certifications, claude))
        .ok_or(DriverNotCertified { driver: DRIVER })?;
    Ok(WorkerProgram {
        program: claude.into_os_string(),
        args: Vec::new(),
        folders: Vec::new(),
        contract: None,
    })
}

/// Returns the first `claude` on the `PATH` of the hub's environment
/// `env`, its links resolved: the program a `cli` Run starts and the
/// certifier probes. A relative `PATH` folder is not searched.
#[must_use]
pub fn resolve(env: &HubEnv) -> Option<PathBuf> {
    search_path(env)
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(CLAUDE))
        .find(|path| path.is_file())
        .and_then(|path| std::fs::canonicalize(path).ok())
}

/// Returns the `PATH` of the hub's environment `env`.
pub(crate) fn search_path(env: &HubEnv) -> Option<&OsStr> {
    env.get(OsStr::new("PATH")).map(OsString::as_os_str)
}

/// Why a `claude -p` Run cannot launch; no process started.
#[derive(Debug, thiserror::Error)]
pub enum CommandError {
    /// `claude auth status` names no login, or could not be read.
    #[error("login_missing: {reason}")]
    LoginMissing {
        /// What `claude auth status` gave.
        reason: String,
    },
    /// The Run settings file could not be written into the Run home.
    #[error("run_home_unavailable: cannot write the Run settings file: {0}")]
    Settings(#[source] io::Error),
    /// The command line is over the Windows limit.
    #[error(transparent)]
    TooLong(#[from] CommandLineTooLong),
}

impl CommandError {
    /// Returns the error code the Run's ending records.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::LoginMissing { .. } => "login_missing",
            Self::Settings(_) => "run_home_unavailable",
            Self::TooLong(_) => "command_line_too_long",
        }
    }
}

/// Builds the `claude -p` program of a Run for the program `claude` that
/// [`launch`] found, on the route `route`, under the provider session id
/// `session_id`, which the turn `turn` starts or resumes: writes the Run
/// settings file into the private home `home`, again on each later turn of
/// the Run, and builds the argument vector with the `AgentReport` schema,
/// naming the settings file in `seen_home`, the private home as the program
/// sees it ([`seen_home`]).
///
/// # Errors
///
/// Returns [`CommandError::Settings`] when the settings file cannot be
/// written, and [`CommandError::TooLong`] when the command line is over the
/// Windows limit.
pub fn command(
    claude: &OsStr,
    route: &Launch,
    home: &Path,
    seen_home: &Path,
    session_id: &str,
    turn: TurnKind,
) -> Result<WorkerProgram, CommandError> {
    let backend = Backend::for_host();
    argv::write_settings(home, backend).map_err(CommandError::Settings)?;
    let settings = seen_home.join(argv::SETTINGS_FILE);
    Ok(argv::argv(&Invocation {
        claude: Path::new(claude),
        route,
        session_id,
        turn,
        settings: &settings,
        backend,
        report_schema: &report_schema::claude(),
    })?)
}

/// Returns the folder where the program of a Run confined as
/// `confinement` sees the Run's private home `run_home`. The Linux jail
/// binds the private home over the operator's home `operator_home`, so a
/// jailed program finds its files there; without the jail, and off Linux,
/// where the hub starts the program without that bind, the host path
/// holds.
#[must_use]
pub fn seen_home<'a>(
    confinement: Confinement,
    run_home: &'a Path,
    operator_home: &'a Path,
) -> &'a Path {
    if cfg!(target_os = "linux") && confinement == Confinement::Jail {
        operator_home
    } else {
        run_home
    }
}

/// Returns the program that prints how the program `claude` that [`launch`]
/// found is signed in: `claude auth status`, whose output [`login`] reads.
#[must_use]
pub fn status(claude: &OsStr) -> WorkerProgram {
    WorkerProgram {
        program: claude.to_owned(),
        args: STATUS_ARGS.map(OsString::from).to_vec(),
        folders: Path::new(claude)
            .parent()
            .map(Path::to_path_buf)
            .into_iter()
            .collect(),
        contract: None,
    }
}

/// Returns the login that `claude auth status` names in `authMethod`, the
/// only field read of its standard output `printed`. A signed-out program
/// exits 1 and still prints the field, so its exit status is not needed.
/// `auth` is the login the program was started on.
///
/// # Errors
///
/// Returns [`CommandError::LoginMissing`] when the program names
/// `authMethod` `none`, prints no `authMethod`, or does not end its output
/// within 10 s.
pub async fn login(
    printed: impl AsyncRead + Unpin,
    auth: LoginAuth,
) -> Result<AuthSource, CommandError> {
    let missing = |reason: String| CommandError::LoginMissing { reason };
    let mut status = Vec::new();
    let mut printed = printed.take(STATUS_BYTES);
    match tokio::time::timeout(STATUS_WAIT, printed.read_to_end(&mut status)).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) => {
            return Err(missing(format!(
                "the output of claude auth status is unreadable: {error}"
            )));
        }
        Err(_) => {
            return Err(missing(
                "claude auth status did not answer within 10 s".to_owned(),
            ));
        }
    }
    let method = serde_json::from_slice::<Value>(&status)
        .ok()
        .and_then(|status| status.get("authMethod")?.as_str().map(str::to_owned))
        .ok_or_else(|| missing("claude auth status printed no authMethod".to_owned()))?;
    auth_source(&method, auth)
}

/// Maps the `authMethod` of `claude auth status` onto a login: a plan
/// login and an OAuth token are a subscription, a key and a key helper an
/// API key, and any other method a third party's, which never equals a
/// configured login.
///
/// # Errors
///
/// Returns [`CommandError::LoginMissing`] for `none`: Claude Code is not
/// signed in. The reason names what repairs the login `auth`.
fn auth_source(method: &str, auth: LoginAuth) -> Result<AuthSource, CommandError> {
    match method {
        "claude.ai" | "oauth_token" => Ok(AuthSource::Subscription),
        "api_key" | "api_key_helper" => Ok(AuthSource::ApiKey),
        "none" => Err(CommandError::LoginMissing {
            reason: format!(
                "claude auth status names authMethod none: Claude Code took no login from the Run; {}",
                match auth {
                    LoginAuth::Subscription =>
                        "make a new token with claude setup-token and save it with eawf setup --claude-token",
                    LoginAuth::ApiKey =>
                        "set a working ANTHROPIC_API_KEY where the hub starts and restart the hub",
                }
            ),
        }),
        _ => Ok(AuthSource::ThirdParty),
    }
}

/// What a `claude -p` session takes from its Run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliRun {
    /// The login `claude auth status` named before launch.
    pub login: AuthSource,
    /// The effort the route passed; `system/init` does not echo it.
    pub effort: String,
    /// The first user message: the Task packet.
    pub prompt: String,
    /// The id of the process the launch started, which a cancel signals
    /// unless `jailed`.
    pub pid: u32,
    /// Whether that process is the Linux jail around the program: ending it
    /// ends the program at once, so a cancel looks for the program in it.
    pub jailed: bool,
    /// The Run, which its judge requests name.
    pub run: RunKey,
    /// The Task worktree the program works in.
    pub cwd: PathBuf,
    /// The home folder as the program sees it.
    pub home: PathBuf,
    /// The temporary folder as the program sees it.
    pub tmp: PathBuf,
}

/// Why a `claude -p` session ended before the program's output did.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// Reading the program or writing the hub failed.
    #[error("claude_io: {0}")]
    Io(#[from] io::Error),
    /// The program ended its output before `system/init`.
    #[error("claude_closed: the program ended its output before system/init")]
    Closed,
    /// The program wrote a line its stream does not admit.
    #[error("claude_protocol: {0}")]
    Protocol(String),
}

/// Starts the `claude -p` session of `run` on its own task, over the
/// program's standard output `claude_out` and input `claude_in`.
///
/// Returns the hub's ends of the session: the worker protocol lines to read
/// and the hub lines to write. A session that fails logs why.
pub(crate) fn attach<R, W>(
    run: CliRun,
    claude_out: R,
    claude_in: W,
) -> (ReadHalf<DuplexStream>, WriteHalf<DuplexStream>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (hub, session) = tokio::io::duplex(PIPE_BYTES);
    tokio::spawn(async move {
        if let Err(error) = drive(&run, claude_out, claude_in, session).await {
            tracing::warn!(%error, "the claude -p session failed");
        }
    });
    tokio::io::split(hub)
}

/// Runs the `claude -p` session of `run`: writes the Task packet as the
/// first user line to the program through `claude_in`, reads its output
/// through `claude_out`, and speaks the worker protocol to the hub through
/// `hub`, until the program's output ends or the hub cancels. The program's
/// input closes after a `result` line, except one that ends a turn the hub
/// interrupted, and when the hub's side ends.
///
/// # Errors
///
/// Returns a [`SessionError`] when the program's output cannot be read, a
/// line is not one of its stream, the output ends before `system/init`, or
/// the hub cannot be written.
pub async fn drive<R, W, H>(
    run: &CliRun,
    claude_out: R,
    claude_in: W,
    hub: H,
) -> Result<(), SessionError>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    H: AsyncRead + AsyncWrite + Unpin,
{
    let (hub_in, hub_out) = tokio::io::split(hub);
    let mut hub_lines = BufReader::new(hub_in).lines();
    let mut session = Session {
        claude: BufReader::new(claude_out).lines(),
        input: Some(claude_in),
        hub: hub_out,
        opening: Some(Opening::default()),
        interrupts: 0,
        interrupted: false,
        judged: HashSet::new(),
        permissions: Permissions::new(run.run.clone(), run.cwd.clone(), &run.home, &run.tmp),
    };
    session.write(&user_line(&run.prompt, None)).await;
    let mut hub_open = true;
    loop {
        let deadline = session.permissions.deadline();
        tokio::select! {
            () = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {
                for response in session.permissions.expire(Instant::now()) {
                    session.respond(&response).await;
                }
            }
            line = session.claude.next_line() => {
                let Some(line) = line? else { return session.finish(run).await };
                session.line(run, &line).await?;
            }
            line = hub_lines.next_line(), if hub_open => {
                match line? {
                    None => {
                        hub_open = false;
                        session.close_input().await;
                    }
                    Some(line) => {
                        if session.control(&line).await {
                            return session.cancel(run).await;
                        }
                    }
                }
            }
        }
    }
}

/// The hub's side of one `claude -p` program.
struct Session<R, W, H> {
    claude: Lines<BufReader<R>>,
    /// The program's input; `None` once closed.
    input: Option<W>,
    hub: H,
    /// What the hello is built from; `None` once the hello is written.
    opening: Option<Opening>,
    /// The interrupt requests sent, which number their ids.
    interrupts: u64,
    /// Whether the hub interrupted the Run, by an interrupt or a steer sent
    /// now.
    interrupted: bool,
    /// The ids of the permission requests that wait for the hub's
    /// judgement and that the program has not withdrawn.
    judged: HashSet<String>,
    /// The program's permission requests, some waiting for the hub.
    permissions: Permissions,
}

/// The lines read before the hello, which must come first: the hello
/// needs the cache lifetime of the first assistant message.
#[derive(Debug, Default)]
struct Opening {
    init: Option<Init>,
    held: Vec<Value>,
}

impl<R, W, H> Session<R, W, H>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    H: AsyncWrite + Unpin,
{
    /// Handles one line of the program's output: forwards it as an event,
    /// writes the hello at the first assistant message or `result`,
    /// answers the program's control requests and turns a `result` into
    /// the report.
    async fn line(&mut self, run: &CliRun, line: &str) -> Result<(), SessionError> {
        let value: Value = serde_json::from_str(line)
            .map_err(|error| SessionError::Protocol(error.to_string()))?;
        let kind = closed::<Line>(&value)?;
        if let Line::System { subtype } = &kind
            && subtype == "init"
            && let Some(opening) = &mut self.opening
        {
            opening.init = Some(closed(&value)?);
        }
        self.forward(value).await?;
        match kind {
            Line::Assistant { message } => self.open(run, message.cache_ttl()).await,
            Line::Result {
                structured_output,
                terminal_reason,
            } => {
                self.open(run, CacheTtl::FiveMinutes).await?;
                self.result(structured_output, terminal_reason.as_deref())
                    .await
            }
            Line::ControlCancelRequest { request_id } => {
                self.judged.remove(&request_id);
                Ok(())
            }
            Line::ControlRequest {
                request_id,
                request,
            } => self.answer(&request_id, &request).await,
            Line::System { .. }
            | Line::User {}
            | Line::StreamEvent {}
            | Line::RateLimitEvent {}
            | Line::ControlResponse {} => Ok(()),
        }
    }

    /// Writes the hello with the cache lifetime `cache_ttl`, then the
    /// events held before it; nothing once it is written.
    async fn open(&mut self, run: &CliRun, cache_ttl: CacheTtl) -> Result<(), SessionError> {
        let Some(opening) = self.opening.take() else {
            return Ok(());
        };
        let init = opening.init.ok_or_else(|| {
            SessionError::Protocol("the stream did not open with system/init".to_owned())
        })?;
        // A key under a plan login is billed in its place.
        let auth_source = if run.login == AuthSource::Subscription && init.api_key_source != NO_KEY
        {
            AuthSource::ApiKey
        } else {
            run.login
        };
        self.send(&WorkerToHub::Hello(Hello {
            protocol: WORKER_PROTOCOL.to_owned(),
            effort_applied: run.effort.clone(),
            model_applied: init.model,
            sdk_version: None,
            cli_version: init.claude_code_version,
            auth_source,
            cache_ttl,
        }))
        .await?;
        for payload in opening.held {
            self.send(&WorkerToHub::Event(WorkerEvent { payload }))
                .await?;
        }
        Ok(())
    }

    /// Writes the report a `result` line's `structured_output` holds, when
    /// it is a valid `AgentReport`, then closes the program's input unless
    /// an interrupt of the hub cut the turn off before it reported, as
    /// `terminal_reason` names, which leaves the Run live. A turn that ended
    /// by itself just as the interrupt came names no cut and ends the Run,
    /// and so does one that reported, though its report is invalid.
    async fn result(
        &mut self,
        structured_output: Option<Value>,
        terminal_reason: Option<&str>,
    ) -> Result<(), SessionError> {
        let cut = self.interrupted
            && structured_output.is_none()
            && terminal_reason.is_some_and(|reason| CUT_REASONS.contains(&reason));
        let report = structured_output.and_then(|output| {
            AgentReport::deserialize(&output)
                .inspect_err(|error| {
                    tracing::warn!(%error, "the claude -p result holds no valid AgentReport");
                })
                .ok()
        });
        if let Some(report) = report {
            self.send(&WorkerToHub::Report(Box::new(ReportMessage { report })))
                .await?;
        }
        if !cut {
            self.close_input().await;
        }
        Ok(())
    }

    /// Answers the program's control request `request_id` with the body
    /// `request`: a permission request from the worker's table at once or
    /// from the hub's judgement once it comes, and any other with an
    /// error.
    ///
    /// # Errors
    ///
    /// Returns [`SessionError::Protocol`] when a permission request does
    /// not name its tool and input, and [`SessionError::Io`] when the
    /// judge request cannot be written to the hub.
    async fn answer(&mut self, request_id: &str, request: &Value) -> Result<(), SessionError> {
        let ControlRequest { subtype } = closed(request)?;
        if subtype != permission::CAN_USE_TOOL {
            let response = json!({
                "subtype": "error",
                "request_id": request_id,
                "error": format!("eawf does not answer {subtype}"),
            });
            self.write(&json!({"type": "control_response", "response": response}))
                .await;
            return Ok(());
        }
        let asked = self
            .permissions
            .ask(request_id, closed(request)?, Instant::now())
            .map_err(|error| SessionError::Protocol(error.to_string()))?;
        match asked {
            Asked::Answer(response) => self.write(&response).await,
            Asked::Judge(judge) => {
                self.judged.insert(request_id.to_owned());
                self.send(&WorkerToHub::GuardJudge(judge)).await?;
            }
        }
        Ok(())
    }

    /// Writes `response`, the answer to a permission request that waited
    /// for the hub, unless the program withdrew the request meanwhile.
    async fn respond(&mut self, response: &Value) {
        let waits = response["response"]["request_id"]
            .as_str()
            .is_some_and(|id| self.judged.remove(id));
        if waits {
            self.write(response).await;
        }
    }

    /// Passes the hub line `line` on to the program: a steer as a user
    /// line with its priority, an interrupt as an `interrupt` control
    /// request, a judgement as the answer to the permission request it
    /// decides. Any other line is not passed on.
    ///
    /// Returns whether the line is a cancel.
    async fn control(&mut self, line: &str) -> bool {
        let control = match serde_json::from_str(line) {
            Ok(HubToWorker::Control(control)) => control,
            Ok(HubToWorker::Answer(answer)) => {
                if let Some(response) = self.permissions.judgement(answer) {
                    self.respond(&response).await;
                }
                return false;
            }
            Err(_) => return false,
        };
        match control {
            HubControl::Steer { priority, text } => {
                // The program interrupts its turn for a steer sent now.
                self.interrupted |= priority == SteerPriority::Now;
                self.write(&user_line(&text, Some(priority))).await;
            }
            HubControl::Interrupt {} => {
                self.interrupts += 1;
                self.interrupted = true;
                let request = json!({
                    "type": "control_request",
                    "request_id": format!("req_{}_interrupt", self.interrupts),
                    "request": {"subtype": "interrupt"},
                });
                self.write(&request).await;
            }
            HubControl::Cancel {} => return true,
        }
        false
    }

    /// Ends the session at the end of the program's output, writing the
    /// hello if no assistant message or `result` wrote it.
    async fn finish(mut self, run: &CliRun) -> Result<(), SessionError> {
        if self
            .opening
            .as_ref()
            .is_some_and(|opening| opening.init.is_none())
        {
            return Err(SessionError::Closed);
        }
        self.open(run, CacheTtl::FiveMinutes).await
    }

    /// Cancels the program of `run`: closes its input and the hub's side,
    /// then sends it SIGTERM if its output has not ended within
    /// [`TERM_GRACE`]. Its owner reaps it.
    async fn cancel(mut self, run: &CliRun) -> Result<(), SessionError> {
        self.close_input().await;
        // The supervisor kills the program 10 s after the cancel it sent, so
        // this grace, which starts with that cancel, runs out first.
        self.hub.shutdown().await?;
        let claude = &mut self.claude;
        let drained = tokio::time::timeout(TERM_GRACE, async {
            while let Ok(Some(_)) = claude.next_line().await {}
        })
        .await;
        if drained.is_err() {
            #[cfg(target_os = "linux")]
            if run.jailed {
                terminate_jailed(run.pid).await;
                return Ok(());
            }
            terminate(run.pid).await;
        }
        Ok(())
    }

    /// Forwards the program's line `payload` to the hub as an event, or
    /// holds it until the hello is written.
    async fn forward(&mut self, payload: Value) -> Result<(), SessionError> {
        match &mut self.opening {
            Some(opening) => {
                opening.held.push(payload);
                Ok(())
            }
            None => {
                self.send(&WorkerToHub::Event(WorkerEvent { payload }))
                    .await
            }
        }
    }

    /// Closes the program's input, which ends its session once its turn
    /// is done.
    async fn close_input(&mut self) {
        if let Some(mut input) = self.input.take() {
            // The input closes when it drops; a failed shutdown leaves
            // nothing else to close.
            let _ = input.shutdown().await;
        }
    }

    /// Writes `message` as one line to the program; a program whose input
    /// is gone gets nothing more.
    async fn write(&mut self, message: &Value) {
        let Some(input) = self.input.as_mut() else {
            return;
        };
        let mut line = message.to_string().into_bytes();
        line.push(b'\n');
        let sent = match input.write_all(&line).await {
            Ok(()) => input.flush().await,
            Err(error) => Err(error),
        };
        if sent.is_err() {
            self.input = None;
        }
    }

    /// Writes `message` as one line to the hub.
    async fn send(&mut self, message: &WorkerToHub) -> Result<(), SessionError> {
        let mut line = serde_json::to_vec(message)
            .map_err(|error| SessionError::Protocol(error.to_string()))?;
        line.push(b'\n');
        self.hub.write_all(&line).await?;
        self.hub.flush().await?;
        Ok(())
    }
}

/// Returns the stream-json user line carrying `text`, with `priority` for
/// a steer.
fn user_line(text: &str, priority: Option<SteerPriority>) -> Value {
    let mut line = json!({
        "type": "user",
        "message": {"role": "user", "content": text},
        "parent_tool_use_id": null,
        "session_id": "",
    });
    if let Some(priority) = priority {
        line["priority"] = json!(priority);
    }
    line
}

/// Sends SIGTERM to the program `pid` and to the process group it leads,
/// if it leads one: a group it does not lead does not exist, so `kill`
/// reports that target and still signals the program.
#[cfg(unix)]
async fn terminate(pid: u32) {
    let mut kill = tokio::process::Command::from(eawf_layout::process::command("kill"));
    kill.args(["-s", "TERM", "--"])
        .arg(format!("-{pid}"))
        .arg(pid.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Err(error) = kill.status().await {
        tracing::warn!(pid, %error, "SIGTERM was not sent to the claude -p program");
    }
}

/// Windows has no SIGTERM: the supervisor's kill after its own grace ends
/// the program's job.
#[cfg(not(unix))]
async fn terminate(_pid: u32) {}

/// Sends SIGTERM to the program in the Linux jail that the process
/// `launched` started. When the program is not found nothing is signalled,
/// as the end of any other process of the jail ends the program with it: its
/// input is closed, and the supervisor's kill after its own grace ends it.
#[cfg(target_os = "linux")]
async fn terminate_jailed(launched: u32) {
    // procfs and cgroupfs answer from memory, but the hub's other Runs wait
    // for nothing read here.
    let sent = tokio::task::spawn_blocking(move || {
        terminate_found(|| jailed_program(Path::new("/proc"), Path::new(CGROUP_ROOT), launched))
    })
    .await
    .map_err(io::Error::other)
    .flatten();
    if let Err(error) = sent {
        tracing::warn!(launched, %error, "SIGTERM was not sent to the jailed claude -p program");
    }
}

/// Sends SIGTERM to the process that `find` names, which it asks again once
/// the process is held.
///
/// # Errors
///
/// Returns [`io::ErrorKind::NotFound`] when `find` names no process or then
/// not the same one, and the operating system error when the process cannot
/// be opened or signalled.
#[cfg(target_os = "linux")]
fn terminate_found(mut find: impl FnMut() -> Option<u32>) -> io::Result<()> {
    let absent = || io::Error::new(io::ErrorKind::NotFound, "the jail shows no one program");
    let program = find().ok_or_else(absent)?;
    let held = eawf_platform::process::ProcessHandle::open(program)?;
    // The id may have passed to another process before it was opened.
    if find() != Some(program) {
        return Err(absent());
    }
    held.terminate()
}

/// The root of the cgroup file system.
#[cfg(target_os = "linux")]
const CGROUP_ROOT: &str = "/sys/fs/cgroup";

/// The process id of the relay inside the jail: bubblewrap stays as the
/// first process and starts the relay as the next.
#[cfg(target_os = "linux")]
const RELAY_PID: u32 = 2;

/// Finds the program in the Linux jail that the process `launched` started,
/// among the processes of the Run's scope: the one child of the relay, which
/// is the second process of the jail. bubblewrap itself, the program's
/// children, and their orphans, which the jail's first process adopts, are
/// none. A process whose entry cannot be read, as it ended or is not the
/// hub's, is passed over.
///
/// `proc` is the procfs and `cgroups` the root of the cgroup file system.
///
/// Returns `None` when the scope or the relay is not found, or when the relay
/// has not one child, as before it started the program.
#[cfg(target_os = "linux")]
fn jailed_program(proc: &Path, cgroups: &Path, launched: u32) -> Option<u32> {
    let cgroup = std::fs::read_to_string(proc.join(launched.to_string()).join("cgroup")).ok()?;
    let scope = cgroup.lines().find_map(|line| line.strip_prefix("0::/"))?;
    let listed = std::fs::read_to_string(cgroups.join(scope).join("cgroup.procs")).ok()?;
    let processes: Vec<ScopeProcess> = listed
        .lines()
        .filter_map(|pid| ScopeProcess::read(proc, pid.parse().ok()?))
        .collect();
    let only = |wanted: &dyn Fn(&ScopeProcess) -> bool| {
        let mut found = processes.iter().filter(|process| wanted(process));
        let first = found.next()?.pid;
        found.next().is_none().then_some(first)
    };
    let init = only(&|process| process.parent == launched)?;
    let relay = only(&|process| process.parent == init && process.inner == RELAY_PID)?;
    only(&|process| process.parent == relay)
}

/// What the kernel says of one process of a Run's scope.
#[cfg(target_os = "linux")]
struct ScopeProcess {
    /// Its id as the hub sees it.
    pid: u32,
    /// The id of its parent as the hub sees it.
    parent: u32,
    /// Its id in the innermost process namespace it is in.
    inner: u32,
}

#[cfg(target_os = "linux")]
impl ScopeProcess {
    /// Reads the process `pid` from the procfs `proc`; `None` when its entry
    /// cannot be read.
    fn read(proc: &Path, pid: u32) -> Option<Self> {
        let status = std::fs::read_to_string(proc.join(pid.to_string()).join("status")).ok()?;
        let last = |name: &str| {
            status
                .lines()
                .find_map(|line| line.strip_prefix(name)?.split_whitespace().last())?
                .parse()
                .ok()
        };
        Some(Self {
            pid,
            parent: last("PPid:")?,
            inner: last("NSpid:")?,
        })
    }
}

/// Reads `value` as `T`.
fn closed<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, SessionError> {
    T::deserialize(value).map_err(|error| SessionError::Protocol(error.to_string()))
}

/// One line of the program's output, by its `type`: the kinds Claude Code
/// writes under the flags [`argv::argv`] passes. Only the fields the
/// session reads are named; the line is forwarded whole.
#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Line {
    System {
        subtype: String,
    },
    Assistant {
        message: AssistantMessage,
    },
    User {},
    StreamEvent {},
    RateLimitEvent {},
    ControlRequest {
        request_id: String,
        request: Value,
    },
    /// Withdraws the program's own request `request_id`.
    ControlCancelRequest {
        request_id: String,
    },
    ControlResponse {},
    Result {
        structured_output: Option<Value>,
        terminal_reason: Option<String>,
    },
}

/// The fields of `system/init` the hello is built from.
#[derive(Debug, Deserialize)]
struct Init {
    model: String,
    claude_code_version: String,
    #[serde(rename = "apiKeySource")]
    api_key_source: String,
}

/// The message of an assistant line.
#[derive(Debug, Deserialize)]
struct AssistantMessage {
    usage: Option<MessageUsage>,
}

impl AssistantMessage {
    /// The prompt cache lifetime the message's cache writes went to: one
    /// hour when any went to the 1 h bucket, else five minutes.
    fn cache_ttl(&self) -> CacheTtl {
        let one_hour = self
            .usage
            .as_ref()
            .and_then(|usage| usage.cache_creation.as_ref())
            .map_or(0, |creation| creation.ephemeral_1h_input_tokens);
        if one_hour > 0 {
            CacheTtl::OneHour
        } else {
            CacheTtl::FiveMinutes
        }
    }
}

#[derive(Debug, Deserialize)]
struct MessageUsage {
    cache_creation: Option<CacheCreation>,
}

#[derive(Debug, Deserialize)]
struct CacheCreation {
    #[serde(default)]
    ephemeral_1h_input_tokens: u64,
}

/// The body of a control request of the program.
#[derive(Debug, Deserialize)]
struct ControlRequest {
    subtype: String,
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::ffi::OsString;
    use std::path::Path;
    use std::time::Duration;

    use eawf_jail::env::HubEnv;
    use eawf_model::worker::{
        AgentReport, AuthSource, CacheTtl, Hello, HubControl, HubToWorker, SteerPriority,
        WorkerToHub,
    };
    use eawf_store::record::LoginAuth;
    use serde_json::{Value, json};
    use tokio::io::{
        AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream, Lines, ReadHalf,
        WriteHalf,
    };
    use tokio::task::JoinHandle;

    use super::{CliRun, CommandError, SessionError, TurnKind, auth_source, drive, launch};
    use crate::worker::supervise::DriverNotCertified;

    type TestResult = Result<(), Box<dyn Error>>;

    const BUFFER: usize = 1 << 20;

    /// Every recorded transcript, recorded with Claude Code 2.1.355.
    const TRANSCRIPTS: [&str; 8] = [
        "c3-isolation.jsonl",
        "c4-json-schema.jsonl",
        "c5-steer-priority-next.jsonl",
        "c6-rate-limit-event.jsonl",
        "interrupt.jsonl",
        "can-use-tool.jsonl",
        "can-use-tool-deny.jsonl",
        "plan-login-init.jsonl",
    ];

    /// A report that matches the `AgentReport` schema.
    fn report() -> Value {
        json!({
            "verdict": "pass",
            "criteria": [{"id": "c1", "outcome": "met", "evidence_refs": ["just test -p demo exits 0"]}],
            "changed_paths": ["src/lib.rs"],
            "artifacts": [],
            "followups": [],
            "summary": "Added the parser and its tests.",
            "question_set": null,
        })
    }

    fn transcript(name: &str) -> Vec<Value> {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/claude-p")
            .join(name);
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The transcript `name` with its `result` line's structured output
    /// set to `output`.
    fn with_output(name: &str, output: &Value) -> Vec<Value> {
        let mut lines = transcript(name);
        let result = lines.last_mut().unwrap();
        assert_eq!(result["type"], "result");
        result["structured_output"] = output.clone();
        lines
    }

    fn run(login: AuthSource) -> CliRun {
        CliRun {
            login,
            effort: "high".to_owned(),
            prompt: "Work on Task DEMO-0001.".to_owned(),
            // No test of a pure stream cancels, so no process is signalled.
            pid: u32::MAX,
            jailed: false,
            run: "RUN-00000001".parse().unwrap(),
            cwd: "/worktree".into(),
            home: "/jail/home".into(),
            tmp: "/tmp".into(),
        }
    }

    /// One session between the test, playing the program on one side and
    /// the supervisor on the other.
    struct Harness {
        /// The lines the session writes to the program's input.
        input: Lines<BufReader<ReadHalf<DuplexStream>>>,
        /// The program's output.
        output: WriteHalf<DuplexStream>,
        /// The worker protocol the session writes to the hub.
        hub_read: Lines<BufReader<ReadHalf<DuplexStream>>>,
        hub_write: WriteHalf<DuplexStream>,
        session: JoinHandle<Result<(), SessionError>>,
    }

    impl Harness {
        fn start(run: CliRun) -> Self {
            let (claude, program) = tokio::io::duplex(BUFFER);
            let (claude_out, claude_in) = tokio::io::split(claude);
            let (hub, session_side) = tokio::io::duplex(BUFFER);
            let session =
                tokio::spawn(async move { drive(&run, claude_out, claude_in, session_side).await });
            let (input, output) = tokio::io::split(program);
            let (hub_read, hub_write) = tokio::io::split(hub);
            Self {
                input: BufReader::new(input).lines(),
                output,
                hub_read: BufReader::new(hub_read).lines(),
                hub_write,
                session,
            }
        }

        /// The next line the session wrote to the program; `None` once the
        /// input is closed.
        async fn next_input(&mut self) -> Option<Value> {
            let line = self.input.next_line().await.unwrap()?;
            Some(serde_json::from_str(&line).unwrap())
        }

        /// Writes `lines` as the program's output.
        async fn emit(&mut self, lines: &[Value]) {
            for line in lines {
                self.output
                    .write_all(format!("{line}\n").as_bytes())
                    .await
                    .unwrap();
            }
        }

        /// Writes `control` as the supervisor.
        async fn control(&mut self, control: HubControl) {
            let line = serde_json::to_string(&HubToWorker::Control(control)).unwrap();
            self.hub_write
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }

        /// Ends the program's output and returns the session's result and
        /// every worker protocol line it wrote.
        async fn end(mut self) -> (Result<(), SessionError>, Vec<WorkerToHub>) {
            self.output.shutdown().await.unwrap();
            let result = self.session.await.unwrap();
            let mut hub = Vec::new();
            while let Ok(Some(line)) = self.hub_read.next_line().await {
                hub.push(WorkerToHub::parse(&line).unwrap());
            }
            (result, hub)
        }
    }

    /// What one replayed transcript gave.
    struct Replayed {
        result: Result<(), SessionError>,
        /// The lines the session wrote to the program.
        sent: Vec<Value>,
        hub: Vec<WorkerToHub>,
    }

    /// Replays `lines` as the program's output once the Task packet came,
    /// then reads its input until the session closes it.
    async fn replay(run: CliRun, lines: &[Value]) -> Replayed {
        let mut harness = Harness::start(run);
        let mut sent = vec![harness.next_input().await.unwrap()];
        harness.emit(lines).await;
        while let Some(line) = harness.next_input().await {
            sent.push(line);
        }
        let (result, hub) = harness.end().await;
        Replayed { result, sent, hub }
    }

    /// The hello, which must be the first line.
    fn hello(hub: &[WorkerToHub]) -> &Hello {
        hub.first()
            .and_then(|line| match line {
                WorkerToHub::Hello(hello) => Some(hello),
                WorkerToHub::Event(_)
                | WorkerToHub::GuardJudge(_)
                | WorkerToHub::ToolCall(_)
                | WorkerToHub::Report(_) => None,
            })
            .expect("the first line is the hello")
    }

    fn events(hub: &[WorkerToHub]) -> Vec<&Value> {
        hub.iter()
            .filter_map(|line| match line {
                WorkerToHub::Event(event) => Some(&event.payload),
                WorkerToHub::Hello(_)
                | WorkerToHub::GuardJudge(_)
                | WorkerToHub::ToolCall(_)
                | WorkerToHub::Report(_) => None,
            })
            .collect()
    }

    fn reports(hub: &[WorkerToHub]) -> Vec<&AgentReport> {
        hub.iter()
            .filter_map(|line| match line {
                WorkerToHub::Report(message) => Some(&message.report),
                WorkerToHub::Hello(_)
                | WorkerToHub::Event(_)
                | WorkerToHub::GuardJudge(_)
                | WorkerToHub::ToolCall(_) => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn every_transcript_replays_as_its_init_hello_then_each_line_as_one_event() {
        for name in TRANSCRIPTS {
            let lines = transcript(name);
            let replayed = replay(run(AuthSource::Subscription), &lines).await;
            replayed.result.unwrap();
            assert_eq!(
                hello(&replayed.hub),
                &Hello {
                    protocol: "1.0".to_owned(),
                    effort_applied: "high".to_owned(),
                    model_applied: "claude-haiku-5-5".to_owned(),
                    sdk_version: None,
                    cli_version: "2.1.355".to_owned(),
                    auth_source: AuthSource::Subscription,
                    cache_ttl: CacheTtl::OneHour,
                },
                "{name}"
            );
            assert_eq!(
                events(&replayed.hub),
                lines.iter().collect::<Vec<_>>(),
                "{name}: every line forwarded whole, in order"
            );
            assert_eq!(replayed.hub.len(), lines.len() + 1, "{name}");
            assert_eq!(
                replayed.sent[0],
                json!({
                    "type": "user",
                    "message": {"role": "user", "content": "Work on Task DEMO-0001."},
                    "parent_tool_use_id": null,
                    "session_id": "",
                }),
                "{name}: the Task packet is the first user line"
            );
        }
    }

    #[tokio::test]
    async fn hello_takes_subscription_from_auth_method_when_api_key_source_is_none() {
        let lines = transcript("plan-login-init.jsonl");
        assert_eq!(lines[0]["apiKeySource"], "none");
        let login = auth_source("claude.ai", LoginAuth::Subscription).unwrap();
        let replayed = replay(run(login), &lines).await;
        assert_eq!(hello(&replayed.hub).auth_source, AuthSource::Subscription);

        let mut keyed = lines.clone();
        keyed[0]["apiKeySource"] = json!("ANTHROPIC_API_KEY");
        let replayed = replay(run(login), &keyed).await;
        assert_eq!(
            hello(&replayed.hub).auth_source,
            AuthSource::ApiKey,
            "a key under a plan login is billed in its place"
        );

        let replayed = replay(
            run(auth_source("api_key", LoginAuth::ApiKey).unwrap()),
            &lines,
        )
        .await;
        assert_eq!(hello(&replayed.hub).auth_source, AuthSource::ApiKey);
    }

    #[test]
    fn auth_method_maps_onto_the_login_and_none_is_login_missing() {
        for (method, login) in [
            ("claude.ai", AuthSource::Subscription),
            ("oauth_token", AuthSource::Subscription),
            ("api_key", AuthSource::ApiKey),
            ("api_key_helper", AuthSource::ApiKey),
            ("third_party", AuthSource::ThirdParty),
            ("", AuthSource::ThirdParty),
        ] {
            for auth in [LoginAuth::Subscription, LoginAuth::ApiKey] {
                assert_eq!(auth_source(method, auth).unwrap(), login, "{method:?}");
            }
        }
        let token = ["claude setup-token", "eawf setup --claude-token"];
        let key = ["ANTHROPIC_API_KEY"];
        for (auth, named, other) in [
            (LoginAuth::Subscription, &token[..], &key[..]),
            (LoginAuth::ApiKey, &key[..], &token[..]),
        ] {
            let refused = auth_source("none", auth).unwrap_err();
            assert!(
                matches!(refused, CommandError::LoginMissing { .. }),
                "{refused:?}"
            );
            let reason = refused.to_string();
            assert!(named.iter().all(|fix| reason.contains(fix)), "{reason}");
            assert!(!other.iter().any(|fix| reason.contains(fix)), "{reason}");
        }
    }

    #[tokio::test]
    async fn json_schema_result_with_an_agent_report_becomes_the_report() {
        let lines = with_output("c4-json-schema.jsonl", &report());
        let replayed = replay(run(AuthSource::Subscription), &lines).await;
        replayed.result.unwrap();
        let expected: AgentReport = serde_json::from_value(report()).unwrap();
        assert_eq!(reports(&replayed.hub), [&expected]);
        assert!(
            matches!(replayed.hub.last(), Some(WorkerToHub::Report(_))),
            "the report follows the result event"
        );
        assert_eq!(replayed.sent.len(), 1, "the input closes after the result");
    }

    #[tokio::test]
    async fn json_schema_result_that_is_no_agent_report_gives_no_report() {
        // The recorded schema had two fields, which no AgentReport is.
        let recorded = transcript("c4-json-schema.jsonl");
        assert!(recorded.last().unwrap()["structured_output"].is_object());
        let invalid = with_output(
            "c4-json-schema.jsonl",
            &json!({"verdict": "pass", "criteria": [], "changed_paths": [], "artifacts": [], "followups": [], "summary": "OK", "question_set": {}}),
        );
        for lines in [recorded, invalid] {
            let replayed = replay(run(AuthSource::Subscription), &lines).await;
            replayed.result.unwrap();
            assert!(reports(&replayed.hub).is_empty());
            assert_eq!(replayed.hub.len(), lines.len() + 1);
        }
    }

    #[tokio::test]
    async fn hello_cache_ttl_is_five_minutes_without_one_hour_writes() {
        let mut lines = transcript("plan-login-init.jsonl");
        lines[1]["message"]["usage"]["cache_creation"] =
            json!({"ephemeral_5m_input_tokens": 7081, "ephemeral_1h_input_tokens": 0});
        let replayed = replay(run(AuthSource::Subscription), &lines).await;
        assert_eq!(hello(&replayed.hub).cache_ttl, CacheTtl::FiveMinutes);

        let no_assistant: Vec<Value> = transcript("plan-login-init.jsonl")
            .into_iter()
            .filter(|line| line["type"] != "assistant")
            .collect();
        let replayed = replay(run(AuthSource::Subscription), &no_assistant).await;
        replayed.result.unwrap();
        assert_eq!(hello(&replayed.hub).cache_ttl, CacheTtl::FiveMinutes);
        assert_eq!(events(&replayed.hub).len(), no_assistant.len());
    }

    #[tokio::test]
    async fn recorded_tier_zero_can_use_tool_is_allowed_on_the_input_with_its_input() {
        let lines = transcript("can-use-tool.jsonl");
        let request = lines
            .iter()
            .find(|line| line["type"] == "control_request")
            .unwrap();
        let replayed = replay(run(AuthSource::Subscription), &lines).await;
        assert_eq!(
            replayed.sent[1..],
            [json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": request["request_id"],
                    "response": {"behavior": "allow", "updatedInput": request["request"]["input"]},
                },
            })]
        );
    }

    #[tokio::test]
    async fn an_unknown_line_kind_ends_the_session_with_a_protocol_error() {
        let mut lines = transcript("plan-login-init.jsonl");
        lines.insert(1, json!({"type": "mystery", "session_id": "x"}));
        let replayed = replay(run(AuthSource::Subscription), &lines).await;
        assert!(
            matches!(replayed.result, Err(SessionError::Protocol(_))),
            "{:?}",
            replayed.result
        );
        assert!(
            replayed.hub.is_empty(),
            "nothing reaches the hub before the hello"
        );

        let mut harness = Harness::start(run(AuthSource::Subscription));
        harness.next_input().await.unwrap();
        harness.output.write_all(b"not json\n").await.unwrap();
        let (result, _) = harness.end().await;
        assert!(
            matches!(result, Err(SessionError::Protocol(_))),
            "{result:?}"
        );
    }

    #[tokio::test]
    async fn output_ending_before_system_init_is_closed_and_a_late_init_is_refused() {
        let mut harness = Harness::start(run(AuthSource::Subscription));
        harness.next_input().await.unwrap();
        let (result, hub) = harness.end().await;
        assert!(matches!(result, Err(SessionError::Closed)), "{result:?}");
        assert!(hub.is_empty());
        let lines = transcript("plan-login-init.jsonl");
        let late = [lines[1].clone(), lines[0].clone()];
        let replayed = replay(run(AuthSource::Subscription), &late).await;
        assert!(
            matches!(replayed.result, Err(SessionError::Protocol(_))),
            "{:?}",
            replayed.result
        );
    }

    #[tokio::test]
    async fn steer_next_writes_one_priority_next_user_line() {
        let lines = transcript("c5-steer-priority-next.jsonl");
        // The recorded steer joined the turn after the tool result.
        let at = lines
            .iter()
            .position(|line| line["isReplay"] == true && line["message"]["content"].is_string())
            .unwrap();
        let mut harness = Harness::start(run(AuthSource::Subscription));
        harness.next_input().await.unwrap();
        harness.emit(&lines[..at]).await;
        let text = "Also include the word BANANA in your final reply.";
        harness
            .control(HubControl::Steer {
                priority: SteerPriority::Next,
                text: text.to_owned(),
            })
            .await;
        let steer = harness.next_input().await.unwrap();
        assert_eq!(
            steer,
            json!({
                "type": "user",
                "message": {"role": "user", "content": text},
                "parent_tool_use_id": null,
                "session_id": "",
                "priority": "next",
            })
        );
        harness.emit(&lines[at..]).await;
        assert_eq!(
            harness.next_input().await,
            None,
            "one line, then the result closes the input"
        );
        let (result, hub) = harness.end().await;
        result.unwrap();
        assert_eq!(events(&hub), lines.iter().collect::<Vec<_>>());
    }

    #[tokio::test]
    async fn interrupt_writes_one_control_request_and_its_turn_end_keeps_the_run_live() {
        let lines = transcript("interrupt.jsonl");
        let answered = lines
            .iter()
            .position(|line| line["type"] == "control_response")
            .unwrap();
        let mut harness = Harness::start(run(AuthSource::Subscription));
        harness.next_input().await.unwrap();
        harness.emit(&lines[..answered]).await;
        harness.control(HubControl::Interrupt {}).await;
        assert_eq!(
            harness.next_input().await.unwrap(),
            json!({
                "type": "control_request",
                "request_id": "req_1_interrupt",
                "request": {"subtype": "interrupt"},
            })
        );
        harness.emit(&lines[answered..]).await;
        assert_eq!(lines.last().unwrap()["subtype"], "error_during_execution");
        let open = tokio::time::timeout(Duration::from_millis(300), harness.next_input()).await;
        assert!(
            open.is_err(),
            "the interrupted turn's result leaves the input open: {open:?}"
        );

        harness
            .control(HubControl::Steer {
                priority: SteerPriority::Now,
                text: "Go on.".to_owned(),
            })
            .await;
        let steer = harness.next_input().await.unwrap();
        assert_eq!(steer["priority"], "now");
        assert_eq!(steer["message"]["content"], "Go on.");
        harness.hub_write.shutdown().await.unwrap();
        assert_eq!(
            harness.next_input().await,
            None,
            "the hub's end closes the input"
        );
        let (result, hub) = harness.end().await;
        result.unwrap();
        assert!(reports(&hub).is_empty());
        assert_eq!(events(&hub).len(), lines.len());
    }

    /// The `interrupt` transcript with the `terminal_reason` of its
    /// `result` line set to `reason`; a null one is left out.
    fn ending_for(reason: &Value) -> Vec<Value> {
        let mut lines = transcript("interrupt.jsonl");
        let result = lines.last_mut().unwrap().as_object_mut().unwrap();
        result.remove("terminal_reason");
        if !reason.is_null() {
            result.insert("terminal_reason".to_owned(), reason.clone());
        }
        lines
    }

    #[tokio::test]
    async fn only_a_result_an_interrupt_cut_off_leaves_the_run_live() {
        let mut cases = vec![(json!("completed"), false), (Value::Null, false)];
        cases.extend(super::CUT_REASONS.map(|reason| (json!(reason), true)));
        for (reason, live) in cases {
            let mut harness = Harness::start(run(AuthSource::Subscription));
            harness.next_input().await.unwrap();
            harness.control(HubControl::Interrupt {}).await;
            harness.next_input().await.unwrap();
            harness.emit(&ending_for(&reason)).await;
            if live {
                // The steer goes out once the result is handled, as the
                // session forwards the result first.
                while let Some(line) = harness.hub_read.next_line().await.unwrap() {
                    if line.contains(r#""type":"result""#) {
                        break;
                    }
                }
                harness
                    .control(HubControl::Steer {
                        priority: SteerPriority::Next,
                        text: "Go on.".to_owned(),
                    })
                    .await;
                let steer = harness.next_input().await;
                assert_eq!(
                    steer.map(|line| line["priority"].clone()),
                    Some(json!("next")),
                    "{reason}"
                );
            } else {
                assert_eq!(harness.next_input().await, None, "{reason} ends the Run");
            }
            harness.end().await.0.unwrap();
        }
    }

    #[tokio::test]
    async fn a_cut_result_that_no_interrupt_of_the_hub_caused_ends_the_run() {
        let replayed = replay(
            run(AuthSource::Subscription),
            &ending_for(&json!("aborted_tools")),
        )
        .await;
        replayed.result.unwrap();
        assert_eq!(replayed.sent.len(), 1, "the input closes after the result");
    }

    /// Has the hub send `control`, then plays the interrupted turn with its
    /// `result` line's structured output set to `output`; returns whether
    /// the session keeps the program's input open after it.
    async fn stays_live(control: HubControl, output: Option<Value>) -> bool {
        let mut harness = Harness::start(run(AuthSource::Subscription));
        harness.next_input().await.unwrap();
        harness.control(control).await;
        harness.next_input().await.unwrap();
        let mut lines = ending_for(&json!("aborted_tools"));
        if let Some(output) = output {
            lines.last_mut().unwrap()["structured_output"] = output;
        }
        harness.emit(&lines).await;
        while let Some(line) = harness.hub_read.next_line().await.unwrap() {
            if line.contains(r#""type":"result""#) {
                break;
            }
        }
        // The result is handled before the next line of the hub.
        harness
            .control(HubControl::Steer {
                priority: SteerPriority::Next,
                text: "Go on.".to_owned(),
            })
            .await;
        let live = harness.next_input().await.is_some();
        harness.end().await.0.unwrap();
        live
    }

    #[tokio::test]
    async fn a_steer_sent_now_counts_as_an_interrupt_and_one_sent_next_does_not() {
        for (priority, live) in [(SteerPriority::Now, true), (SteerPriority::Next, false)] {
            let text = "Look here first.".to_owned();
            let steer = HubControl::Steer { priority, text };
            assert_eq!(stays_live(steer, None).await, live, "{priority:?}");
        }
    }

    #[tokio::test]
    async fn a_cut_turn_that_carries_a_report_ends_the_run_even_with_an_invalid_one() {
        for output in [report(), json!({"verdict": "none of the verdicts"})] {
            assert!(
                !stays_live(HubControl::Interrupt {}, Some(output.clone())).await,
                "{output}"
            );
        }
    }

    #[test]
    fn cut_reasons_are_those_of_the_agent_sdk_worker() -> TestResult {
        let steer = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../worker/claude/src/steer.ts");
        let source = std::fs::read_to_string(steer)?;
        let (_, list) = source
            .split_once("const CUT_REASONS")
            .and_then(|(_, rest)| rest.split_once("new Set(["))
            .ok_or("steer.ts names no CUT_REASONS")?;
        let (list, _) = list.split_once(']').ok_or("the list does not end")?;
        let reasons: Vec<&str> = list
            .split(',')
            .map(|reason| reason.trim().trim_matches('"'))
            .filter(|reason| !reason.is_empty())
            .collect();
        assert_eq!(reasons, super::CUT_REASONS);
        Ok(())
    }

    #[tokio::test]
    async fn adapter_reads_control_cancel_request() {
        use eawf_model::worker::{HubAnswer, Judgement, Reply};

        let lines = transcript("can-use-tool.jsonl");
        let asked = lines
            .iter()
            .position(|line| line["type"] == "control_request")
            .unwrap();
        let mut harness = Harness::start(run(AuthSource::Subscription));
        harness.next_input().await.unwrap();
        harness.emit(&lines[..2]).await;
        for id in ["withdrawn", "kept"] {
            let mut request = lines[asked].clone();
            request["request_id"] = json!(id);
            request["request"]["tool_name"] = json!("Bash");
            request["request"]["input"] = json!({"command": "git push"});
            harness.emit(&[request]).await;
        }
        harness
            .emit(&[json!({"type": "control_cancel_request", "request_id": "withdrawn"})])
            .await;
        let mut judged = Vec::new();
        // The session forwards the withdrawal before it acts on it, and acts
        // on it before it reads the hub's next line.
        loop {
            let line = harness.hub_read.next_line().await.unwrap();
            match WorkerToHub::parse(&line.expect("the session goes on")).unwrap() {
                WorkerToHub::GuardJudge(request) => judged.push(request.id),
                WorkerToHub::Event(event) if event.payload["type"] == "control_cancel_request" => {
                    break;
                }
                WorkerToHub::Hello(_)
                | WorkerToHub::Event(_)
                | WorkerToHub::ToolCall(_)
                | WorkerToHub::Report(_) => {}
            }
        }
        assert_eq!(judged.len(), 2, "both requests went to the hub");
        for id in judged {
            let answer = HubToWorker::Answer(HubAnswer {
                answer: id,
                reply: Reply::Judgement(Judgement::Allow {
                    rule_id: "test.allow".to_owned(),
                }),
            });
            let line = serde_json::to_string(&answer).unwrap();
            harness
                .hub_write
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }
        let answered = harness.next_input().await.unwrap();
        assert_eq!(
            answered["response"]["request_id"], "kept",
            "the withdrawn request gets no answer: {answered}"
        );
        harness.end().await.0.unwrap();
    }

    #[test]
    fn launch_finds_claude_on_the_hub_path_and_refuses_without_one_or_uncertified() -> TestResult {
        let root = tempfile::tempdir()?;
        let bin = std::fs::canonicalize(root.path())?.join("bin");
        std::fs::create_dir_all(&bin)?;
        let claude = bin.join(super::CLAUDE);
        std::fs::write(&claude, "")?;
        let empty = std::fs::canonicalize(root.path())?.join("empty");
        std::fs::create_dir_all(&empty)?;
        let path = std::env::join_paths([&empty, &bin])?;
        let env: HubEnv = [(OsString::from("PATH"), path)].into_iter().collect();
        assert_eq!(super::resolve(&env), Some(claude));
        let certifications = root.path().join(crate::worker::cli::certify::FILE);

        let refused = DriverNotCertified { driver: "cli" };
        assert_eq!(
            launch(&env, &certifications),
            Err(refused),
            "a claude with no passed probe is not launched"
        );
        assert_eq!(launch(&HubEnv::new(), &certifications), Err(refused));
        assert_eq!(super::resolve(&HubEnv::new()), None);
        let relative: HubEnv = [(OsString::from("PATH"), OsString::from("bin"))]
            .into_iter()
            .collect();
        assert_eq!(
            super::resolve(&relative),
            None,
            "a relative folder is not searched"
        );
        Ok(())
    }

    /// Writes the executable fake `claude` with the shell `body` into a new
    /// `bin/` under `root`, and returns its path and a hub environment whose
    /// `PATH` is that folder.
    #[cfg(target_os = "linux")]
    fn fake_claude(
        root: &Path,
        body: &str,
    ) -> Result<(std::path::PathBuf, HubEnv), Box<dyn Error>> {
        use std::os::unix::fs::PermissionsExt as _;
        let bin = std::fs::canonicalize(root)?.join("bin");
        std::fs::create_dir_all(&bin)?;
        let claude = bin.join("claude");
        std::fs::write(&claude, format!("#!/bin/sh\n{body}"))?;
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755))?;
        let env = [(OsString::from("PATH"), bin.into_os_string())]
            .into_iter()
            .collect();
        Ok((claude, env))
    }

    #[test]
    fn command_writes_the_settings_and_builds_the_argv() -> TestResult {
        use eawf_config::model::{AtLeastOne, Provider};

        let root = tempfile::tempdir()?;
        let claude = root.path().join("bin").join(super::CLAUDE);
        let home = root.path().join("home");
        std::fs::create_dir_all(&home)?;
        let route = crate::route::Launch {
            provider: Provider::Claude,
            model: "claude-opus-5-5".to_owned(),
            effort_requested: "high".to_owned(),
            effort: "high".to_owned(),
            max_turns: Some(AtLeastOne::try_from(40)?),
            fallback: None,
        };
        let session = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let fresh = TurnKind::Fresh;
        let program = super::command(claude.as_os_str(), &route, &home, &home, session, fresh)?;
        assert_eq!(program.program, claude.as_os_str());
        let args: Vec<&str> = program.args.iter().filter_map(|arg| arg.to_str()).collect();
        let after = |flag: &str| {
            args.iter()
                .position(|arg| *arg == flag)
                .map(|at| args[at + 1])
        };
        assert_eq!(args[0], "-p");
        assert_eq!(after("--session-id"), Some(session));
        let settings = home.join("claude-settings.json");
        assert_eq!(after("--settings"), settings.to_str());
        assert!(settings.is_file(), "the Run settings file is written");
        let schema = crate::worker::report_schema::claude().to_string();
        assert_eq!(after("--json-schema"), Some(schema.as_str()));
        assert_eq!(
            program.folders,
            [claude.parent().ok_or("no folder")?.to_path_buf()],
            "the jail shows the claude folder"
        );

        let missing = root.path().join("absent");
        let refused = super::command(
            claude.as_os_str(),
            &route,
            &missing,
            &missing,
            session,
            fresh,
        );
        assert!(
            matches!(&refused, Err(CommandError::Settings(error)) if error.kind() == std::io::ErrorKind::NotFound),
            "{refused:?}"
        );
        assert_eq!(
            refused.err().map(|error| error.code()),
            Some("run_home_unavailable")
        );
        Ok(())
    }

    #[test]
    fn status_runs_auth_status_and_shows_the_folder_of_claude() {
        let claude = Path::new("bin").join(super::CLAUDE);
        let status = super::status(claude.as_os_str());
        assert_eq!(status.program, claude.as_os_str());
        assert_eq!(status.args, ["auth", "status"]);
        assert_eq!(status.folders, [Path::new("bin")]);
    }

    #[tokio::test(start_paused = true)]
    async fn login_reads_auth_method_alone_and_refuses_output_that_names_none() {
        let named = br#"{"authMethod":"claude.ai","apiKeySource":"none"}"#; // pragma: allowlist secret
        assert_eq!(
            super::login(&named[..], LoginAuth::Subscription)
                .await
                .unwrap(),
            AuthSource::Subscription
        );
        for printed in ["{\"authMethod\":\"none\"}", "not json", "", "{}"] {
            let refused = super::login(printed.as_bytes(), LoginAuth::Subscription).await;
            assert!(
                matches!(refused, Err(CommandError::LoginMissing { .. })),
                "{printed:?}: {refused:?}"
            );
        }
        // The program holds its output open and prints nothing.
        let (_program, silent) = tokio::io::duplex(1);
        let asked = tokio::time::Instant::now();
        let refused = super::login(silent, LoginAuth::Subscription).await;
        let waited = asked.elapsed();
        assert!(
            waited >= Duration::from_secs(10) && waited < Duration::from_millis(10_010),
            "{waited:?}"
        );
        assert_eq!(
            refused.err().map(|error| error.code()),
            Some("login_missing")
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn command_names_the_settings_file_where_a_jailed_program_sees_it() -> TestResult {
        use eawf_config::model::Provider;
        use eawf_jail::Confinement;

        let root = tempfile::tempdir()?;
        let claude = root.path().join("bin").join(super::CLAUDE);
        let home = root.path().join("hub/runs/RUN-00000042/home");
        let operator = root.path().join("operator");
        std::fs::create_dir_all(&home)?;
        let route = crate::route::Launch {
            provider: Provider::Claude,
            model: "claude-opus-5-5".to_owned(),
            effort_requested: "high".to_owned(),
            effort: "high".to_owned(),
            max_turns: None,
            fallback: None,
        };
        let session = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let claude = claude.as_os_str();
        let settings = |program: &crate::worker::supervise::WorkerProgram| {
            let args = &program.args;
            let at = args.iter().position(|arg| arg == "--settings")?;
            args.get(at + 1).map(std::path::PathBuf::from)
        };

        let seen = super::seen_home(Confinement::Jail, &home, &operator);
        let jailed = super::command(claude, &route, &home, seen, session, TurnKind::Fresh)?;
        assert_eq!(
            settings(&jailed),
            Some(operator.join("claude-settings.json")),
            "the jail binds the Run home over the operator's home"
        );
        assert!(home.join("claude-settings.json").is_file());
        assert!(!operator.join("claude-settings.json").exists());

        let seen = super::seen_home(Confinement::Off, &home, &operator);
        let unjailed = super::command(claude, &route, &home, seen, session, TurnKind::Fresh)?;
        assert_eq!(settings(&unjailed), Some(home.join("claude-settings.json")));
        Ok(())
    }

    // The program runs its own child, which must not outlive the cancel.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_closes_stdin_then_sends_sigterm_after_the_grace_and_leaves_no_orphan()
    -> TestResult {
        use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
        use std::process::Stdio;

        use tokio::io::AsyncReadExt as _;

        let root = tempfile::tempdir()?;
        let dir = std::fs::canonicalize(root.path())?;
        let (claude, _) = fake_claude(
            &dir,
            "cat > \"$1/stdin.jsonl\"\n: > \"$1/closed\"\nsleep 60 &\necho $! > \"$1/sleep.pid\"\nwait\n",
        )?;
        let mut command = eawf_layout::process::command(&claude);
        command
            .arg(&dir)
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = tokio::process::Command::from(command).spawn()?;
        let pid = child.id().ok_or("no pid")?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err("the streams are not piped".into());
        };
        let (mut output, mut input) = super::attach(
            CliRun {
                pid,
                ..run(AuthSource::Subscription)
            },
            stdout,
            stdin,
        );
        let cancel = serde_json::to_string(&HubToWorker::Control(HubControl::Cancel {}))?;
        input.write_all(format!("{cancel}\n").as_bytes()).await?;
        let cancelled = tokio::time::Instant::now();

        let mut hub = String::new();
        tokio::time::timeout(Duration::from_secs(2), output.read_to_string(&mut hub)).await??;
        assert_eq!(hub, "", "the hub's side ends at the cancel");
        while !dir.join("closed").exists() {
            assert!(
                cancelled.elapsed() < Duration::from_secs(2),
                "stdin was not closed"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let status = tokio::time::timeout(Duration::from_secs(30), child.wait()).await??;
        let waited = cancelled.elapsed();
        assert_eq!(status.signal(), Some(15), "SIGTERM ended it: {status:?}");
        assert!(waited >= super::TERM_GRACE, "SIGTERM came after {waited:?}");
        assert!(
            waited < super::TERM_GRACE + Duration::from_secs(5),
            "{waited:?}"
        );

        let stdin = std::fs::read_to_string(dir.join("stdin.jsonl"))?;
        let lines: Vec<Value> = stdin
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        assert_eq!(
            lines.len(),
            1,
            "only the Task packet, no cancel line: {stdin}"
        );
        assert_eq!(lines[0]["type"], "user");

        let sleep = std::fs::read_to_string(dir.join("sleep.pid"))?;
        let stat = Path::new("/proc").join(sleep.trim()).join("stat");
        let gone = || {
            std::fs::read_to_string(&stat).map_or(true, |stat| {
                stat.rsplit_once(')')
                    .is_some_and(|(_, rest)| rest.trim_start().starts_with('Z'))
            })
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !gone() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the program's child outlived it"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cli_run_goes_from_its_init_hello_to_its_report_under_the_supervisor() -> TestResult {
        use crate::worker::supervise::Launcher;
        use crate::worker::supervise::tests::{Fixture, SUBSCRIPTION};

        let root = tempfile::tempdir()?;
        let (claude, env) = fake_claude(
            root.path(),
            "[ \"$1 $2\" = \"auth status\" ] && { echo '{\"authMethod\":\"claude.ai\"}'; exit 0; }\n\
             here=$(dirname \"$0\")\n\
             printf '%s\\n' \"$@\" > \"$here/argv.txt\"\n\
             IFS= read -r prompt\n\
             printf '%s\\n' \"$prompt\" > \"$here/stdin.jsonl\"\n\
             cat \"$here/transcript.jsonl\"\n\
             cat >> \"$here/stdin.jsonl\"\n",
        )?;
        let bin = claude.parent().ok_or("no folder")?;
        let lines = with_output("plan-login-init.jsonl", &report());
        let transcript: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(bin.join("transcript.jsonl"), transcript)?;
        let layer = format!("{SUBSCRIPTION}[providers.claude]\ndriver = \"cli\"\n");
        let fixture = Fixture::with(Launcher::Drivers, &layer, |workers| workers.env = env).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        let launch = fixture.of("run.launch", &run)?;
        assert_eq!(launch[0]["driver"], "cli", "{launch:?}");
        let phases = fixture.of("run.phase", &run)?;
        let hello = phases
            .iter()
            .find(|phase| phase["phase"] == "hello")
            .ok_or("no hello phase")?;
        assert_eq!(
            hello["hello"],
            json!({
                "model_applied": "claude-haiku-5-5",
                "effort_applied": "high",
                "sdk_version": null,
                "cli_version": "2.1.355",
                "auth_source": "subscription",
                "cache_ttl": "1h",
            })
        );
        let session = fixture.of("run.session", &run)?;
        assert_eq!(session[0]["provider_session"], lines[0]["session_id"]);
        assert_eq!(fixture.of("usage", &run)?.len(), 1);

        let argv = std::fs::read_to_string(bin.join("argv.txt"))?;
        let args: Vec<&str> = argv.lines().collect();
        assert_eq!(args[0], "-p");
        let settings = args
            .iter()
            .position(|arg| *arg == "--settings")
            .map(|at| args[at + 1])
            .ok_or("no --settings")?;
        let in_run_home = Path::new(&format!("ABC-{run}"))
            .join("home")
            .join("claude-settings.json");
        assert!(Path::new(settings).ends_with(in_run_home), "{settings}");
        let stdin = std::fs::read_to_string(bin.join("stdin.jsonl"))?;
        let first: Value = serde_json::from_str(stdin.lines().next().ok_or("no input")?)?;
        assert_eq!(first["type"], "user");
        assert!(
            first["message"]["content"]
                .as_str()
                .is_some_and(|text| !text.is_empty())
        );
        Ok(())
    }

    #[test]
    fn command_relaunches_a_salvage_turn_in_the_same_run_home_with_resume() -> TestResult {
        use eawf_config::model::Provider;

        let root = tempfile::tempdir()?;
        let claude = root.path().join("bin").join(super::CLAUDE);
        let home = root.path().join("home");
        std::fs::create_dir_all(&home)?;
        let route = crate::route::Launch {
            provider: Provider::Claude,
            model: "claude-opus-5-5".to_owned(),
            effort_requested: "high".to_owned(),
            effort: "high".to_owned(),
            max_turns: None,
            fallback: None,
        };
        let session = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let claude = claude.as_os_str();
        super::command(claude, &route, &home, &home, session, TurnKind::Fresh)?;
        let salvage = super::command(claude, &route, &home, &home, session, TurnKind::Salvage)
            .map_err(|error| format!("the salvage turn did not relaunch: {error}"))?;
        let args = &salvage.args;
        let after = |flag: &str| {
            let at = args.iter().position(|arg| arg == flag)?;
            args.get(at + 1).and_then(|arg| arg.to_str())
        };
        assert_eq!(after("--resume"), Some(session));
        assert!(!args.iter().any(|arg| arg == "--session-id"));
        assert_eq!(after("--tools"), Some(""));
        assert_eq!(after("--max-turns"), Some("2"));
        Ok(())
    }

    /// A fake `claude` that answers `auth status` with a plan login and
    /// otherwise records its arguments and input as `argv-<n>.txt` and
    /// `stdin-<n>.jsonl`, the `n`th launch from 0. It writes `fresh`,
    /// exiting 1, or under `--resume` the first two lines of `resume`,
    /// system/init and the assistant line that opens the hello, then waits
    /// for the hub's steer before the rest, exiting 0.
    #[cfg(target_os = "linux")]
    fn relaunching_claude(
        root: &Path,
        fresh: &[Value],
        resume: &[Value],
    ) -> Result<(std::path::PathBuf, HubEnv), Box<dyn Error>> {
        let (claude, env) = fake_claude(
            root,
            "[ \"$1 $2\" = \"auth status\" ] && { echo '{\"authMethod\":\"claude.ai\"}'; exit 0; }\n\
             here=$(dirname \"$0\")\n\
             mode=fresh\n\
             for arg in \"$@\"; do [ \"$arg\" = --resume ] && mode=resume; done\n\
             n=$(ls \"$here\" | grep -c '^argv-')\n\
             printf '%s\\n' \"$@\" > \"$here/argv-$n.txt\"\n\
             IFS= read -r prompt\n\
             printf '%s\\n' \"$prompt\" > \"$here/stdin-$n.jsonl\"\n\
             if [ \"$mode\" = resume ]; then\n\
               cat \"$here/resume-head.jsonl\"\n\
               IFS= read -r steer\n\
               printf '%s\\n' \"$steer\" >> \"$here/stdin-$n.jsonl\"\n\
               cat \"$here/resume-tail.jsonl\"\n\
             else\n\
               cat \"$here/fresh.jsonl\"\n\
             fi\n\
             cat >> \"$here/stdin-$n.jsonl\"\n\
             [ \"$mode\" = resume ]\n",
        )?;
        let bin = claude.parent().ok_or("no folder")?;
        let (head, tail) = resume.split_at(2);
        let files = [
            ("fresh.jsonl", fresh),
            ("resume-head.jsonl", head),
            ("resume-tail.jsonl", tail),
        ];
        for (name, lines) in files {
            let text: String = lines.iter().map(|line| format!("{line}\n")).collect();
            std::fs::write(bin.join(name), text)?;
        }
        Ok((claude, env))
    }

    /// The arguments and input lines of the fake's launch `n`.
    #[cfg(target_os = "linux")]
    fn launched(bin: &Path, n: usize) -> Result<(Vec<String>, Vec<Value>), Box<dyn Error>> {
        let args = std::fs::read_to_string(bin.join(format!("argv-{n}.txt")))?
            .lines()
            .map(str::to_owned)
            .collect();
        let input = std::fs::read_to_string(bin.join(format!("stdin-{n}.jsonl")))?
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<_, _>>()?;
        Ok((args, input))
    }

    #[cfg(target_os = "linux")]
    fn after<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
        let at = args.iter().position(|arg| arg == flag)?;
        args.get(at + 1).map(String::as_str)
    }

    /// The `plan-login-init` transcript ending in a `result` of `subtype`
    /// without a report.
    #[cfg(target_os = "linux")]
    fn ending_in(subtype: &str) -> Vec<Value> {
        let mut lines = transcript("plan-login-init.jsonl");
        let result = lines.last_mut().unwrap();
        result["subtype"] = json!(subtype);
        result["is_error"] = json!(true);
        lines
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_turn_capped_cli_run_salvages_by_resuming_its_session_without_tools() -> TestResult {
        use crate::worker::supervise::Launcher;
        use crate::worker::supervise::tests::{Fixture, SUBSCRIPTION};

        let root = tempfile::tempdir()?;
        let resume = with_output("plan-login-init.jsonl", &report());
        let (claude, env) =
            relaunching_claude(root.path(), &ending_in("error_max_turns"), &resume)?;
        let bin = claude.parent().ok_or("no folder")?;
        let layer = format!("{SUBSCRIPTION}[providers.claude]\ndriver = \"cli\"\n");
        let fixture = Fixture::with(Launcher::Drivers, &layer, |workers| workers.env = env).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        assert_eq!(ended["salvaged"], true, "{ended}");
        assert!(
            fixture
                .of("run.error", &run)?
                .iter()
                .all(|error| error["code"] != "run_home_unavailable"),
            "no run_home_unavailable"
        );
        let (first, _) = launched(bin, 0)?;
        assert!(after(&first, "--session-id").is_some(), "{first:?}");
        let (salvage, input) = launched(bin, 1)?;
        let recorded = transcript("plan-login-init.jsonl")[0]["session_id"].clone();
        assert_eq!(
            after(&salvage, "--resume"),
            recorded.as_str(),
            "{salvage:?}"
        );
        assert!(!salvage.iter().any(|arg| arg == "--session-id"));
        assert_eq!(after(&salvage, "--tools"), Some(""));
        assert_eq!(after(&salvage, "--max-turns"), Some("2"));
        assert!(
            input.iter().any(|line| line["priority"] == "now"
                && line["message"]["content"] == crate::worker::exit::SALVAGE_MESSAGE),
            "the salvage steer reached the program: {input:?}"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_crashed_cli_run_is_retried_by_a_run_that_resumes_its_session() -> TestResult {
        use crate::worker::supervise::Launcher;
        use crate::worker::supervise::tests::{Fixture, SUBSCRIPTION};

        let root = tempfile::tempdir()?;
        let resume = with_output("plan-login-init.jsonl", &report());
        let crash = ending_in("error_during_execution");
        let (claude, env) = relaunching_claude(root.path(), &crash, &resume)?;
        let bin = claude.parent().ok_or("no folder")?;
        let layer = format!("{SUBSCRIPTION}[providers.claude]\ndriver = \"cli\"\n");
        let fixture = Fixture::with(Launcher::Drivers, &layer, |workers| workers.env = env).await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["exit_class"], "crash", "{ended}");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let retry = loop {
            let opened = fixture
                .records()?
                .into_iter()
                .find(|record| record["kind"] == "run.open" && record["data"]["retry_of"] == run);
            if let Some(opened) = opened {
                break opened["data"]["run"]
                    .as_str()
                    .ok_or("no run key")?
                    .to_owned();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "no retry Run opened"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        let retried = fixture.ended(&retry).await?;
        assert_eq!(retried["status"], "COMPLETED", "{retried}");
        let (first, _) = launched(bin, 0)?;
        assert!(after(&first, "--session-id").is_some(), "{first:?}");
        let (again, input) = launched(bin, 1)?;
        let recorded = transcript("plan-login-init.jsonl")[0]["session_id"].clone();
        assert_eq!(after(&again, "--resume"), recorded.as_str(), "{again:?}");
        assert!(!again.iter().any(|arg| arg == "--session-id"));
        assert_ne!(
            after(&again, "--tools"),
            Some(""),
            "a retry keeps its tools"
        );
        assert!(
            input.iter().any(|line| line["message"]["content"]
                .as_str()
                .is_some_and(|text| text.contains("continue where it stopped"))),
            "the resume steer reached the program: {input:?}"
        );
        Ok(())
    }

    /// The user layer of a Claude Run on the plan login and this driver.
    #[cfg(target_os = "linux")]
    fn cli_layer() -> String {
        format!(
            "{}[providers.claude]\ndriver = \"cli\"\n",
            crate::worker::supervise::tests::SUBSCRIPTION
        )
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cli_auth_status_runs_in_the_run_jail() -> TestResult {
        use crate::worker::supervise::Launcher;
        use crate::worker::supervise::tests::Fixture;

        let root = tempfile::tempdir()?;
        let (claude, mut env) = fake_claude(
            root.path(),
            "here=$(dirname \"$0\")\n\
             if [ \"$1 $2\" = \"auth status\" ]; then\n\
               env > \"$here/auth-env.txt\"\n\
               pwd > \"$here/auth-cwd.txt\"\n\
               echo '{\"authMethod\":\"oauth_token\"}'\n\
               exit 0\n\
             fi\n\
             IFS= read -r prompt\n\
             cat \"$here/transcript.jsonl\"\n",
        )?;
        let bin = claude.parent().ok_or("no folder")?;
        let lines = with_output("plan-login-init.jsonl", &report());
        let transcript: String = lines.iter().map(|line| format!("{line}\n")).collect();
        std::fs::write(bin.join("transcript.jsonl"), transcript)?;
        for name in [
            "EAWF_TEST_UNLISTED",
            "CLAUDE_CONFIG_DIR",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ] {
            env.insert(name.into(), "of the hub".into());
        }
        let fixture =
            Fixture::with(Launcher::Drivers, &cli_layer(), |workers| workers.env = env).await?;
        let run = fixture.run().await?;
        assert_eq!(fixture.ended(&run).await?["status"], "COMPLETED");

        let seen = std::fs::read_to_string(bin.join("auth-env.txt"))?;
        let value = |name: &str| {
            seen.lines()
                .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
        };
        let home = fixture.run_home(&run).join("home");
        // No message shows what was seen: a leak would put the variables of
        // whoever runs the test in its output.
        assert_eq!(value("CLAUDE_CONFIG_DIR"), home.to_str());
        assert_eq!(value("HOME"), home.to_str());
        assert_eq!(value("EAWF_RUN"), Some(run.as_str()));
        assert_eq!(value("EAWF_TEST_UNLISTED"), None);
        assert_eq!(value("CLAUDE_CODE_OAUTH_TOKEN"), Some("made-up-token"));
        let cwd = std::fs::read_to_string(bin.join("auth-cwd.txt"))?;
        assert!(cwd.trim().ends_with("abc-0001"), "in the worktree: {cwd}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resumed_cli_run_after_recovery_passes_resume() -> TestResult {
        use eawf_model::run::{RunBinding, RunRecord};
        use eawf_model::status::RunStatus;
        use eawf_store::log::NewRecord;
        use eawf_store::record::{
            Activity, Body, EntityCreated, EntityRow, Provider, RequestStamp, RunKind, RunOpen,
            RunSession, RunStatusSet,
        };

        use crate::worker::supervise::Launcher;
        use crate::worker::supervise::tests::{Fixture, TASK};

        let root = tempfile::tempdir()?;
        let resume = with_output("plan-login-init.jsonl", &report());
        let (claude, env) = relaunching_claude(root.path(), &[], &resume)?;
        let bin = claude.parent().ok_or("no folder")?;
        // Recovery stops the scopes of its instance, which every test
        // process of the user shares, so this hub has one of its own.
        let instance = eawf_layout::Instance::parse(&format!("t{}-cli", std::process::id()))?;
        let fixture = Fixture::with(Launcher::Drivers, &cli_layer(), |workers| {
            workers.env = env;
            workers.instance = instance;
        })
        .await?;
        let run: eawf_model::keys::RunKey = "RUN-00000001".parse()?;
        let session = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let left = [
            Body::EntityCreated(EntityCreated {
                request: RequestStamp::new("runtime.task.dispatch", "first", &json!({}))?,
                entity: EntityRow::Run(RunRecord {
                    key: run.clone(),
                    binding: RunBinding::Task(TASK.parse()?),
                    status: RunStatus::Queued,
                    exit_class: None,
                    salvaged: false,
                    retry_of: None,
                    interrupted_cause: None,
                    worktree_disposition: None,
                }),
            }),
            Body::RunOpen(Box::new(RunOpen {
                run: run.clone(),
                kind: RunKind::Worker,
                provider: Provider::Claude,
                harness: None,
                session_ref: session.to_owned(),
                task_key: Some(TASK.parse()?),
                job_key: None,
                parent_run: None,
                retry_of: None,
                activity: Activity::Implement,
                rules_digest: None,
                memory_ids: None,
                memory_digest: None,
                memory_bytes: None,
            })),
            Body::RunStatus(RunStatusSet::moved(run.clone(), RunStatus::Running, None)),
            Body::RunSession(RunSession {
                run: run.clone(),
                provider_session: session.to_owned(),
            }),
        ];
        let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        for body in left {
            let actor = "hub".to_owned();
            state.submit(NewRecord { actor, body })?.await?;
        }
        drop(state);
        let closed = fixture.hub.repos.close(&"ABC".parse()?).await;
        drop(closed.map_err(|error| error.to_string())?);

        crate::recovery::at_boot(&fixture.hub).await;

        let ended = fixture.ended(run.as_str()).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        let (args, input) = launched(bin, 0)?;
        assert_eq!(after(&args, "--resume"), Some(session), "{args:?}");
        assert!(!args.iter().any(|arg| arg == "--session-id"), "{args:?}");
        assert!(
            input
                .iter()
                .any(|line| line["message"]["content"] == crate::recovery::RESUME_STEER),
            "{input:?}"
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cli_cancel_sends_sigterm_before_the_supervisor_kills() -> TestResult {
        use eawf_model::runtime_ops::RunControl;
        use eawf_model::status::RunStatus;
        use eawf_store::record::RequestStamp;

        use crate::worker::supervise::Launcher;
        use crate::worker::supervise::tests::Fixture;

        let root = tempfile::tempdir()?;
        let (claude, env) = fake_claude(
            root.path(),
            "[ \"$1 $2\" = \"auth status\" ] && { echo '{\"authMethod\":\"claude.ai\"}'; exit 0; }\n\
             here=$(dirname \"$0\")\n\
             trap ': > \"$here/terminated\"; exit 143' TERM\n\
             IFS= read -r prompt\n\
             cat \"$here/opening.jsonl\"\n\
             cat > /dev/null\n\
             : > \"$here/closed\"\n\
             while :; do sleep 0.02; done\n",
        )?;
        let bin = claude.parent().ok_or("no folder")?;
        let opening: String = transcript("plan-login-init.jsonl")[..2]
            .iter()
            .map(|line| format!("{line}\n"))
            .collect();
        std::fs::write(bin.join("opening.jsonl"), opening)?;
        let fixture =
            Fixture::with(Launcher::Drivers, &cli_layer(), |workers| workers.env = env).await?;
        let run = fixture.run().await?;
        fixture
            .wait_for("run.phase", &run, |phase| phase["phase"] == "hello")
            .await?;
        // On a clock that stands still only the test lets a grace run out,
        // however long the program and the hub take to act.
        let still = crate::scheduler::queue::testing::stop_clock();
        let sending = fixture
            .hub
            .workers
            .send(
                &run.parse()?,
                &"ABC".parse()?,
                &RequestStamp::new("runtime.run.control.request", "cancel", &json!({}))?,
                RunControl::Cancel,
            )
            .map_err(|not_sent| format!("the cancel was not sent: {not_sent:?}"))?;
        let reached = async |mark: &str| {
            while !bin.join(mark).exists() {
                std::thread::sleep(Duration::from_millis(2));
                tokio::task::yield_now().await;
            }
        };
        reached("closed").await;
        assert!(!bin.join("terminated").exists(), "SIGTERM came at once");

        tokio::time::advance(Duration::from_millis(5_001)).await;
        reached("terminated").await;

        drop(still);
        tokio::time::resume();
        assert_eq!(sending.settled().await.status, RunStatus::Cancelled);
        assert_eq!(fixture.ended(&run).await?["status"], "CANCELLED");
        Ok(())
    }

    /// A process of a scope: its id, and when its status can be read, its
    /// parent and its id in the jail.
    #[cfg(target_os = "linux")]
    type Listed = (u32, Option<(u32, u32)>);

    /// Writes a procfs and a cgroup file system under `root` in which the
    /// process 10 runs in the scope `run.scope` with `processes`.
    #[cfg(target_os = "linux")]
    fn scope_of(root: &Path, processes: &[Listed]) -> TestResult {
        let scope = root.join("cgroup/user/run.scope");
        std::fs::create_dir_all(&scope)?;
        let mut listed = String::new();
        for (pid, known) in processes {
            listed.push_str(&format!("{pid}\n"));
            let entry = root.join("proc").join(pid.to_string());
            std::fs::create_dir_all(&entry)?;
            std::fs::write(entry.join("cgroup"), "0::/user/run.scope\n")?;
            if let Some((parent, inner)) = known {
                let status = format!("Name:\tx\nPPid:\t{parent}\nNSpid:\t{pid}\t{inner}\n");
                std::fs::write(entry.join("status"), status)?;
            }
        }
        std::fs::write(scope.join("cgroup.procs"), listed)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn jailed_program_is_the_one_child_of_the_relay() -> TestResult {
        // The launched bubblewrap, the jail's first process and the relay.
        let jail = [
            (10, Some((1, 10))),
            (11, Some((10, 1))),
            (12, Some((11, 2))),
        ];
        let claude = (14, Some((12, 4)));
        let child = (15, Some((14, 5)));
        let orphan = (16, Some((11, 6)));
        let unreadable = (17, None);
        let cases: [(&str, &[Listed], Option<u32>); 6] = [
            ("the program alone", &[claude], Some(14)),
            (
                "with a child, an orphan and an unreadable process",
                &[unreadable, orphan, child, claude],
                Some(14),
            ),
            ("no program yet", &[], None),
            ("no program yet, unreadable process", &[unreadable], None),
            ("an unreadable program", &[(14, None), child], None),
            ("two children", &[claude, (18, Some((12, 7)))], None),
        ];
        for (case, rest, found) in cases {
            let root = tempfile::tempdir()?;
            scope_of(root.path(), &[&jail[..], rest].concat())?;
            let find = |launched| {
                let (proc, cgroups) = (root.path().join("proc"), root.path().join("cgroup"));
                super::jailed_program(&proc, &cgroups, launched)
            };
            assert_eq!(find(10), found, "{case}");
            assert_eq!(find(99), None, "{case}: the launched process is gone");
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn jailed_program_is_not_found_before_the_relay_or_without_a_scope() -> TestResult {
        let root = tempfile::tempdir()?;
        let (proc, cgroups) = (root.path().join("proc"), root.path().join("cgroup"));
        let find = || super::jailed_program(&proc, &cgroups, 10);
        assert_eq!(find(), None, "no procfs entry");
        scope_of(root.path(), &[(10, Some((1, 10)))])?;
        assert_eq!(find(), None, "the launch has not started bubblewrap");
        scope_of(root.path(), &[(10, Some((1, 10))), (11, Some((10, 1)))])?;
        assert_eq!(find(), None, "no relay");
        std::fs::remove_dir_all(&cgroups)?;
        assert_eq!(find(), None, "no cgroup file system");
        std::fs::write(proc.join("10/cgroup"), "1:name=x:/run.scope\n")?;
        assert_eq!(find(), None, "a cgroup of version 1 only");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn terminate_found_signals_no_process_the_second_look_does_not_name() -> TestResult {
        use std::os::unix::process::ExitStatusExt as _;

        let mut child = std::process::Command::new("sleep").arg("600").spawn()?;
        let pid = child.id();
        // The first look names the child, as if the id had passed to it from
        // the program that ended before it was opened.
        for second in [None, Some(pid + 1)] {
            let mut looks = [Some(pid), second].into_iter();
            let refused = super::terminate_found(|| looks.next().flatten());
            assert_eq!(
                refused.map_err(|error| error.kind()),
                Err(std::io::ErrorKind::NotFound),
                "{second:?}"
            );
        }

        // SIGKILL ends the child only if no SIGTERM did before.
        child.kill()?;
        assert_eq!(child.wait()?.signal(), Some(9));
        Ok(())
    }

    /// A cli Run whose `claude auth status` runs without end, on a clock
    /// that stands still since before it started.
    #[cfg(target_os = "linux")]
    struct HangingStatus {
        _root: tempfile::TempDir,
        fixture: crate::worker::supervise::tests::Fixture,
        run: String,
        /// The process id of `claude auth status`.
        pid: String,
        still: std::sync::mpsc::Sender<()>,
    }

    #[cfg(target_os = "linux")]
    impl HangingStatus {
        /// Needs a current-thread runtime.
        async fn start() -> Result<Self, Box<dyn Error>> {
            use crate::worker::supervise::Launcher;
            use crate::worker::supervise::tests::Fixture;

            let root = tempfile::tempdir()?;
            let (claude, env) = fake_claude(
                root.path(),
                "here=$(dirname \"$0\")\n\
                 echo $$ > \"$here/pid.new\"\n\
                 mv \"$here/pid.new\" \"$here/pid\"\n\
                 exec sleep 600\n",
            )?;
            let fixture =
                Fixture::with(Launcher::Drivers, &cli_layer(), |workers| workers.env = env).await?;
            let still = crate::scheduler::queue::testing::stop_clock();
            let run = fixture.run().await?;
            let file = claude.with_file_name("pid");
            until(|| file.exists()).await;
            let pid = std::fs::read_to_string(file)?.trim().to_owned();
            Ok(Self {
                _root: root,
                fixture,
                run,
                pid,
                still,
            })
        }

        /// Whether the status process ended, reaped or not.
        fn gone(&self) -> bool {
            std::fs::read_to_string(Path::new("/proc").join(&self.pid).join("stat"))
                .map_or(true, |stat| stat.contains(") Z "))
        }
    }

    /// Lets the hub's tasks run, on a clock that stands still, until `ready`
    /// holds.
    #[cfg(target_os = "linux")]
    async fn until(mut ready: impl FnMut() -> bool) {
        while !ready() {
            std::thread::sleep(Duration::from_millis(2));
            tokio::task::yield_now().await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cli_cancel_during_auth_status_kills_it_and_ends_the_run_at_once() -> TestResult {
        use eawf_model::runtime_ops::RunControl;
        use eawf_model::status::RunStatus;
        use eawf_store::record::RequestStamp;

        let hanging = HangingStatus::start().await?;
        let sending = hanging
            .fixture
            .hub
            .workers
            .send(
                &hanging.run.parse()?,
                &"ABC".parse()?,
                &RequestStamp::new("runtime.run.control.request", "cancel", &json!({}))?,
                RunControl::Cancel,
            )
            .map_err(|not_sent| format!("the cancel was not sent: {not_sent:?}"))?;
        // The clock never moves, so no limit of the hub ends it.
        until(|| hanging.gone()).await;

        drop(hanging.still);
        tokio::time::resume();
        assert_eq!(sending.settled().await.status, RunStatus::Cancelled);
        let ended = hanging.fixture.ended(&hanging.run).await?;
        assert_eq!(ended["status"], "CANCELLED", "{ended}");
        assert_eq!(ended["exit_class"], "cancelled", "{ended}");
        assert!(ended["request"].is_object(), "names its cancel: {ended}");
        assert!(hanging.fixture.of("run.error", &hanging.run)?.is_empty());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cli_auth_status_is_killed_at_its_limit() -> TestResult {
        let hanging = HangingStatus::start().await?;
        tokio::time::advance(Duration::from_millis(9_990)).await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
        assert!(!hanging.gone(), "killed before the limit");
        tokio::time::advance(Duration::from_millis(20)).await;
        until(|| hanging.gone()).await;

        drop(hanging.still);
        tokio::time::resume();
        let ended = hanging.fixture.ended(&hanging.run).await?;
        assert_eq!(ended["status"], "FAILED", "{ended}");
        let errors = hanging.fixture.of("run.error", &hanging.run)?;
        assert_eq!(errors[0]["code"], "login_missing", "{errors:?}");
        Ok(())
    }
}
