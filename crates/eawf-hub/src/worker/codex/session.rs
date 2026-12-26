//! One Codex session: its private home, thread and turn.
//!
//! The hub drives `codex app-server` over JSON-RPC and speaks the worker
//! protocol on the other side, so the supervisor reads a Codex Run like any
//! other worker: `initialize` and `account/read` give the hello its login,
//! `thread/start` its model and, forwarded as an event, the provider
//! session, one `turn/start`
//! carries the Task with the `AgentReport` schema as its output schema,
//! every app-server notification is forwarded whole as an event, and the
//! turn's final message becomes the report. The app-server's output is
//! untrusted: each line is read by the generated closed model.

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};

use eawf_jail::env::HubEnv;
use eawf_jail::provider::CODEX_SETTINGS;
use eawf_model::keys::RunKey;
use eawf_model::worker::{
    AgentReport, AuthSource, CacheTtl, Hello, HubControl, HubToWorker, ReportMessage, WorkerEvent,
    WorkerToHub,
};
use eawf_platform::replace::put_in_place;
use eawf_store::record::LoginAuth;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{
    AsyncBufReadExt as _, AsyncRead, AsyncWrite, AsyncWriteExt as _, BufReader, DuplexStream,
    Lines, ReadHalf, WriteHalf,
};

use crate::worker::codex::requests::{self, Action, Approvals};
use crate::worker::codex::types::{
    Account, AskForApproval, ClientInfo, GetAccountParams, GetAccountResponse, InitializeParams,
    InitializeResponse, ItemCompletedNotification, MessagePhase, RequestId, SandboxPolicy,
    ServerMessage, TextUserInput, ThreadItem, ThreadStartParams, ThreadStartResponse,
    TurnCompletedNotification, TurnStartParams, TurnStartResponse, TurnStatus, UserInput, method,
};
use crate::worker::supervise::{DriverNotCertified, WorkerProgram};

/// The name `driver_not_certified` gives this driver.
const DRIVER: &str = "codex";

/// The file name of the program a Codex worker runs, and its arguments.
const PROGRAM: &str = if cfg!(windows) { "codex.exe" } else { "codex" };
/// Codex's npm package, below a `node_modules` folder, and the script in it
/// that the package's `codex` links to.
const NPM_PACKAGE: &str = "@openai/codex";
const NPM_ENTRY: &str = "bin/codex.js";

/// The file name of the Node.js program.
const NODE: &str = if cfg!(windows) { "node.exe" } else { "node" };

const ARGS: [&str; 4] = ["app-server", "--listen", "stdio://", "--strict-config"];

/// The bytes the pipe between a session and the supervisor buffers.
const PIPE_BYTES: usize = 64 << 10;

/// The worker protocol version the session speaks.
const WORKER_PROTOCOL: &str = "1.0";

/// The name the hub gives itself in `initialize`.
const CLIENT_NAME: &str = "eawf";

/// The file Codex reads its configuration from in its home.
pub const CONFIG_FILE: &str = "config.toml";

/// The name [`CONFIG_FILE`] has until it is whole.
const STAGED_CONFIG: &str = "config.toml.new";

/// The configuration of a Run's private Codex home. The worktree's
/// `AGENTS.md` is not read, because the Run gets its rules as developer
/// instructions; memories, hooks, plugins and every other feature that
/// reaches past the Run are off.
pub const CONFIG: &str = "\
project_doc_max_bytes = 0

[features]
apps = false
browser_use = false
computer_use = false
hooks = false
image_generation = false
in_app_browser = false
memories = false
plugins = false
remote_plugin = false
skill_mcp_dependency_install = false
tool_suggest = false
";

/// The variable that holds the API key of a Run on an API key, which the
/// jail passes on from the hub's environment.
pub(crate) const API_KEY: &str = "OPENAI_API_KEY";

/// The model provider a Run on an API key names. Codex's own provider sends
/// a key only once Codex stored it as a login, so the Run names one that
/// reads the key from the environment. Codex takes neither the choice of a
/// provider nor a provider's settings from a repository's own
/// configuration, so a worktree cannot send the key elsewhere.
const KEY_PROVIDER: &str = "eawf_api_key";

/// The address of the OpenAI API, a host of the Codex provider class of the
/// egress proxy.
const API_URL: &str = "https://api.openai.com/v1";

/// Returns the configuration of the private Codex home of a Run on the
/// login `auth`: [`CONFIG`], and on an API key the provider that reads the
/// key. It names the variable of the key and never holds the key. Codex
/// passes that variable to no command it starts, nor to the snapshot of the
/// shell it keeps in this home. Only a repository Codex trusts could undo
/// that, and this home trusts none.
fn config(auth: LoginAuth) -> String {
    match auth {
        LoginAuth::Subscription => CONFIG.to_owned(),
        // A top-level key comes before the first table.
        LoginAuth::ApiKey => format!(
            "model_provider = \"{KEY_PROVIDER}\"\n{CONFIG}\n\
             [model_providers.{KEY_PROVIDER}]\n\
             name = \"OpenAI\"\n\
             base_url = \"{API_URL}\"\n\
             wire_api = \"responses\"\n\
             env_key = \"{API_KEY}\"\n\n\
             [shell_environment_policy]\n\
             exclude = [\"{API_KEY}\"]\n"
        ),
    }
}

/// Returns the program that runs a Codex worker: the first `codex` on the
/// `PATH` of the hub's environment `env`, its links resolved and the
/// folders it starts from visible in the jail, as `codex app-server` on its
/// standard streams, which refuses a configuration field this Codex does
/// not know, so the private home's settings cannot be dropped silently. The
/// supervisor puts [`attach`] between it and the worker protocol.
///
/// # Errors
///
/// Returns [`DriverNotCertified`] when no absolute folder of that `PATH`
/// holds a `codex`; the route then falls back.
pub fn launch(env: &HubEnv) -> Result<WorkerProgram, DriverNotCertified> {
    let codex = resolve(env).ok_or(DriverNotCertified { driver: DRIVER })?;
    Ok(WorkerProgram {
        folders: folders(&codex, env),
        program: codex.into_os_string(),
        args: ARGS.map(OsString::from).to_vec(),
        contract: None,
    })
}

/// Returns the first `codex` on the `PATH` of the hub's environment `env`,
/// its links resolved. A relative `PATH` folder is not searched.
fn resolve(env: &HubEnv) -> Option<PathBuf> {
    on_hub_path(env, PROGRAM)
}

/// Returns the first file `program` in an absolute folder of the `PATH` of
/// the hub's environment `env`, its links resolved.
fn on_hub_path(env: &HubEnv, program: &str) -> Option<PathBuf> {
    env.get(OsStr::new("PATH"))
        .into_iter()
        .flat_map(std::env::split_paths)
        .filter(|folder| folder.is_absolute())
        .map(|folder| folder.join(program))
        .find(|path| path.is_file())
        .and_then(|path| std::fs::canonicalize(path).ok())
}

/// Returns the folders the program `codex`, a resolved path, starts from:
/// its own folder for a plain binary. The npm package's `bin/codex.js` is a
/// Node.js script that reads its package's `package.json` and starts the
/// binary of the platform package, so it gets its package, the platform
/// package where Node.js finds it outside that one, and the folder of the
/// `node` on the `PATH` of the hub's environment `env`, which the jail's
/// own `PATH` may lack.
fn folders(codex: &Path, env: &HubEnv) -> Vec<PathBuf> {
    let package = codex
        .ancestors()
        .nth(2)
        .filter(|package| package.ends_with(NPM_PACKAGE) && codex.ends_with(NPM_ENTRY));
    let Some(package) = package else {
        return codex.parent().map(Path::to_path_buf).into_iter().collect();
    };
    let platform = platform_package(package).filter(|platform| !platform.starts_with(package));
    let node = on_hub_path(env, NODE).and_then(|node| node.parent().map(Path::to_path_buf));
    std::iter::once(package.to_path_buf())
        .chain(platform)
        .chain(node)
        .collect()
}

/// Returns the folder of Codex's package for this platform, as Node.js
/// resolves it from the npm package `package`: in the `node_modules` of the
/// nearest folder at or above it that holds one.
fn platform_package(package: &Path) -> Option<PathBuf> {
    let name = platform_name();
    package
        .ancestors()
        .map(|folder| folder.join("node_modules").join(&name))
        .find(|platform| platform.is_dir())
}

/// Returns the name of Codex's npm package for this platform.
fn platform_name() -> String {
    let os = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => other,
    };
    format!("{NPM_PACKAGE}-{os}-{arch}")
}

/// Starts the Codex session of `run` on its own task, over the app-server's
/// standard output `codex_out` and input `codex_in`.
///
/// Returns the hub's ends of the session: the worker protocol lines to read
/// and the hub lines to write. Closing the writing end stops the session;
/// a session that ends without a report logs why.
pub(crate) fn attach<R, W>(
    run: CodexRun,
    codex_out: R,
    codex_in: W,
) -> (ReadHalf<DuplexStream>, WriteHalf<DuplexStream>)
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (hub, session) = tokio::io::duplex(PIPE_BYTES);
    tokio::spawn(async move {
        if let Err(error) = drive(&run, codex_out, codex_in, session).await {
            tracing::warn!(%error, "the Codex session ended without a report");
        }
    });
    tokio::io::split(hub)
}

/// Writes the configuration of the private Codex home `home`, the private
/// home of a Run on the login `auth`, which the jail names `CODEX_HOME`,
/// again for each worker of the Run. The login the jail
/// binds into the home is neither read nor written. A new file is renamed
/// into place, so a link or a pipe the Run put there is replaced.
///
/// # Errors
///
/// Returns the I/O error of writing `<home>/config.toml`.
pub fn write_home(home: &Path, auth: LoginAuth) -> io::Result<()> {
    let mut file = crate::worker::supervise::fresh_file(home, STAGED_CONFIG)?;
    io::Write::write_all(&mut file, config(auth).as_bytes())?;
    drop(file);
    put_in_place(&home.join(STAGED_CONFIG), &home.join(CONFIG_FILE))
}

/// What a Codex session takes from its Run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexRun {
    /// The Run, which the session's guard requests name.
    pub run: RunKey,
    /// The login the Run is configured with.
    pub auth: LoginAuth,
    /// The model the route resolved.
    pub model: String,
    /// The effort the route resolved, already one the model lists.
    pub effort: String,
    /// The working directory: the Task worktree or the Run home.
    pub cwd: PathBuf,
    /// The first user message: the Task packet.
    pub prompt: String,
    /// The rules projection, given as developer instructions.
    pub developer_instructions: String,
}

/// Why a Codex session ended without a report.
#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    /// Reading the app-server or writing either side failed.
    #[error("codex_io: {0}")]
    Io(#[from] io::Error),
    /// The app-server ended its output before the turn completed.
    #[error("codex_closed: the app-server ended its output {during}")]
    Closed {
        /// What the session was waiting for.
        during: &'static str,
    },
    /// The app-server wrote a line its protocol does not admit.
    #[error("codex_protocol: {0}")]
    Protocol(String),
    /// The app-server answered a request with an error.
    #[error("codex_refused: {method} answered {code}: {message}")]
    Refused {
        /// The request's method.
        method: &'static str,
        /// The JSON-RPC error code.
        code: i64,
        /// The error message.
        message: String,
    },
    /// `account/read` names no account: Codex is not signed in.
    #[error("codex_not_signed_in: account/read reports no account")]
    NotSignedIn,
    /// The turn ended `failed` or `interrupted`.
    #[error("codex_turn_ended: the turn ended {status}: {message}")]
    TurnEnded {
        /// The turn's status.
        status: &'static str,
        /// The turn's error message; empty without one.
        message: String,
    },
    /// The turn completed without a final message that is an `AgentReport`.
    #[error("codex_report_invalid: {0}")]
    Report(String),
}

/// Runs the Codex session of `run`: speaks JSON-RPC to the app-server
/// through `codex_out` and `codex_in`, and the worker protocol to the hub
/// through `hub`, from `initialize` until the turn's report is written or
/// the hub closes its side or sends a cancel. The app-server's input is
/// closed when this returns.
///
/// # Errors
///
/// Returns a [`SessionError`] when the session ends without a report for
/// a reason other than the hub stopping it; the hub then reads the end of
/// its side without one.
pub async fn drive<R, W, H>(
    run: &CodexRun,
    codex_out: R,
    codex_in: W,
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
        codex: BufReader::new(codex_out).lines(),
        input: codex_in,
        hub: hub_out,
        next_id: 0,
        held: Some(Vec::new()),
        approvals: Approvals::new(run.run.clone(), run.cwd.clone()),
    };
    let (thread, turn) = session.open(run).await?;
    let mut answer = FinalMessage::default();
    loop {
        tokio::select! {
            line = session.codex.next_line() => {
                let line = line?.ok_or(SessionError::Closed { during: "during the turn" })?;
                let (value, message) = parse(&line)?;
                let ServerMessage::Notification(notification) = &message else {
                    session.other(value, message).await?;
                    continue;
                };
                match notification.method.as_str() {
                    method::ITEM_COMPLETED => {
                        let item: ItemCompletedNotification = closed(&notification.params)?;
                        if item.thread_id == thread && item.turn_id == turn {
                            answer.note(item.item);
                        }
                        session.event(value).await?;
                    }
                    method::TURN_COMPLETED => {
                        let completed: TurnCompletedNotification = closed(&notification.params)?;
                        session.event(value).await?;
                        if completed.thread_id == thread && completed.turn.id == turn {
                            let report = answer.report(&completed)?;
                            return session.send(&WorkerToHub::Report(Box::new(ReportMessage { report }))).await;
                        }
                    }
                    _ => {
                        requests::check(notification)?;
                        session.event(value).await?;
                    }
                }
            }
            line = hub_lines.next_line() => {
                let Some(line) = line? else { return Ok(()) };
                match serde_json::from_str(&line) {
                    Ok(HubToWorker::Control(HubControl::Cancel {})) => return Ok(()),
                    Ok(HubToWorker::Control(HubControl::Steer { text, .. })) => {
                        session.call(method::TURN_STEER, &requests::steer(&thread, &turn, text)).await?;
                    }
                    Ok(HubToWorker::Control(HubControl::Interrupt {})) => {
                        session.call(method::TURN_INTERRUPT, &requests::interrupt(&thread, &turn)).await?;
                    }
                    Ok(HubToWorker::Answer(answer)) => {
                        if let Some(decided) = session.approvals.judgement(answer) {
                            session.write(&decided).await?;
                        }
                    }
                    // The hub writes only worker protocol lines.
                    Err(_) => {}
                }
            }
        }
    }
}

/// The hub's side of one app-server connection.
struct Session<R, W, H> {
    codex: Lines<BufReader<R>>,
    input: W,
    hub: H,
    next_id: i64,
    /// The events read before the hello, which must come first; `None`
    /// once the hello is written.
    held: Option<Vec<Value>>,
    /// The app-server's requests, and those waiting for the hub.
    approvals: Approvals,
}

impl<R, W, H> Session<R, W, H>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    H: AsyncWrite + Unpin,
{
    /// Initializes the connection, reads the login, starts the thread,
    /// writes the hello and starts the turn.
    ///
    /// Returns the thread id and the turn id.
    async fn open(&mut self, run: &CodexRun) -> Result<(String, String), SessionError> {
        let initialize = InitializeParams {
            capabilities: None,
            client_info: ClientInfo {
                name: CLIENT_NAME.to_owned(),
                title: None,
                version: env!("CARGO_PKG_VERSION").to_owned(),
            },
        };
        let (_, answer) = self.request(method::INITIALIZE, &initialize).await?;
        let _: InitializeResponse = closed(&answer)?;
        self.notify(method::INITIALIZED).await?;
        let (_, answer) = self
            .request(method::ACCOUNT_READ, &GetAccountParams::default())
            .await?;
        let auth_source = auth_source(&answer, run.auth)?;
        let thread = ThreadStartParams {
            approval_policy: Some(AskForApproval::OnRequest),
            cwd: Some(run.cwd.to_string_lossy().into_owned()),
            developer_instructions: Some(run.developer_instructions.clone()),
            model: Some(run.model.clone()),
            ..ThreadStartParams::default()
        };
        let (line, answer) = self.request(method::THREAD_START, &thread).await?;
        let started: ThreadStartResponse = closed(&answer)?;
        // The answer names the provider session, so it reaches the hub with
        // the notifications.
        self.event(line).await?;
        self.hello(Hello {
            protocol: WORKER_PROTOCOL.to_owned(),
            effort_applied: run.effort.clone(),
            model_applied: started.model,
            sdk_version: None,
            cli_version: started.thread.cli_version,
            auth_source,
            cache_ttl: CacheTtl::FiveMinutes,
        })
        .await?;
        let turn = TurnStartParams {
            thread_id: started.thread.id.clone(),
            input: vec![UserInput::Text(Box::new(TextUserInput {
                text: run.prompt.clone(),
                text_elements: None,
            }))],
            effort: Some(run.effort.clone()),
            output_schema: Some(report_schema()),
            sandbox_policy: Some(sandbox_policy()?),
            ..TurnStartParams::default()
        };
        let (_, answer) = self.request(method::TURN_START, &turn).await?;
        let turn: TurnStartResponse = closed(&answer)?;
        Ok((started.thread.id, turn.turn.id))
    }

    /// Sends the request `method` with `params` and reads until its answer,
    /// handling every other line on the way.
    ///
    /// Returns the answer's line and its result.
    async fn request<P: Serialize>(
        &mut self,
        method: &'static str,
        params: &P,
    ) -> Result<(Value, Value), SessionError> {
        let id = self.call(method, params).await?;
        loop {
            let line = self
                .codex
                .next_line()
                .await?
                .ok_or(SessionError::Closed { during: method })?;
            let (value, message) = parse(&line)?;
            match message {
                ServerMessage::Response(response) if response.id == id => {
                    return Ok((value, response.result));
                }
                ServerMessage::Error(error) if error.id == id => {
                    return Err(SessionError::Refused {
                        method,
                        code: error.error.code,
                        message: error.error.message,
                    });
                }
                message @ (ServerMessage::Request(_)
                | ServerMessage::Notification(_)
                | ServerMessage::Response(_)
                | ServerMessage::Error(_)) => self.other(value, message).await?,
            }
        }
    }

    /// Sends the request `method` with `params` without waiting for its
    /// answer, which the session drops when it comes.
    ///
    /// Returns the request's id.
    async fn call<P: Serialize>(
        &mut self,
        method: &'static str,
        params: &P,
    ) -> Result<RequestId, SessionError> {
        self.next_id += 1;
        let id = RequestId::Integer(self.next_id);
        self.write(&json!({"id": id, "method": method, "params": params}))
            .await?;
        Ok(id)
    }

    /// Sends the notification `method` without params.
    async fn notify(&mut self, method: &str) -> Result<(), SessionError> {
        self.write(&json!({"method": method})).await
    }

    /// Writes `message` as one line to the app-server.
    async fn write(&mut self, message: &Value) -> Result<(), SessionError> {
        let mut line = message.to_string().into_bytes();
        line.push(b'\n');
        self.input.write_all(&line).await?;
        self.input.flush().await?;
        Ok(())
    }

    /// Handles a line that answers nothing the session waits for: a
    /// notification is forwarded, a request of the app-server is answered
    /// or sent to the hub for judgement, and a stray answer is dropped.
    async fn other(&mut self, value: Value, message: ServerMessage) -> Result<(), SessionError> {
        match message {
            ServerMessage::Notification(notification) => {
                requests::check(&notification)?;
                self.event(value).await
            }
            ServerMessage::Request(request) => match self.approvals.answer(request)? {
                Action::Answer(answer) => self.write(&answer).await,
                Action::Judge(judge) => self.send(&WorkerToHub::GuardJudge(judge)).await,
            },
            ServerMessage::Response(_) | ServerMessage::Error(_) => Ok(()),
        }
    }

    /// Forwards the app-server message `payload` to the hub as an event,
    /// or holds it until the hello is written.
    async fn event(&mut self, payload: Value) -> Result<(), SessionError> {
        match &mut self.held {
            Some(held) => {
                held.push(payload);
                Ok(())
            }
            None => {
                self.send(&WorkerToHub::Event(WorkerEvent { payload }))
                    .await
            }
        }
    }

    /// Writes `hello`, then the events held before it.
    async fn hello(&mut self, hello: Hello) -> Result<(), SessionError> {
        self.send(&WorkerToHub::Hello(hello)).await?;
        for payload in self.held.take().unwrap_or_default() {
            self.send(&WorkerToHub::Event(WorkerEvent { payload }))
                .await?;
        }
        Ok(())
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

/// The agent message a turn ends with: its declared final answer, else its
/// last message.
#[derive(Debug, Default)]
struct FinalMessage {
    text: Option<String>,
    declared: bool,
}

impl FinalMessage {
    /// Notes one completed item of the turn.
    fn note(&mut self, item: ThreadItem) {
        let ThreadItem::AgentMessage(message) = item else {
            return;
        };
        let declared = message.phase == Some(MessagePhase::FinalAnswer);
        if declared || !self.declared {
            self.text = Some(message.text);
            self.declared = declared;
        }
    }

    /// Returns the report of the turn `completed`.
    fn report(self, completed: &TurnCompletedNotification) -> Result<AgentReport, SessionError> {
        let status = match completed.turn.status {
            TurnStatus::Completed => None,
            TurnStatus::Failed => Some("failed"),
            TurnStatus::Interrupted => Some("interrupted"),
            TurnStatus::InProgress => Some("in progress"),
        };
        if let Some(status) = status {
            return Err(SessionError::TurnEnded {
                status,
                message: completed
                    .turn
                    .error
                    .as_ref()
                    .map(|error| error.message.clone())
                    .unwrap_or_default(),
            });
        }
        let text = self.text.ok_or_else(|| {
            SessionError::Report("the turn ended with no agent message".to_owned())
        })?;
        serde_json::from_str(&text).map_err(|error| SessionError::Report(error.to_string()))
    }
}

/// Maps the `account/read` answer of a Run on the login `auth` onto the
/// login source of the hello. Codex names no account for a provider that
/// reads its key from the environment, and says that the provider needs no
/// OpenAI login: on an API key that pair is the key.
///
/// # Errors
///
/// Returns [`SessionError::NotSignedIn`] for any other answer without an
/// account, and [`SessionError::Protocol`] for one that is no account
/// answer.
fn auth_source(answer: &Value, auth: LoginAuth) -> Result<AuthSource, SessionError> {
    let answer: GetAccountResponse = closed(answer)?;
    let Some(account) = answer.account else {
        return if auth == LoginAuth::ApiKey && !answer.requires_openai_auth {
            Ok(AuthSource::ApiKey)
        } else {
            Err(SessionError::NotSignedIn)
        };
    };
    Ok(match account {
        Account::ApiKey(_) => AuthSource::ApiKey,
        Account::Chatgpt(_) => AuthSource::Subscription,
        Account::AmazonBedrock(_) | Account::Gcp(_) => AuthSource::ThirdParty,
    })
}

/// The JSON Schema of the `AgentReport` the turn's final message must
/// match.
fn report_schema() -> Value {
    eawf_model::schema::schemas()["AgentReport"]
        .as_value()
        .clone()
}

/// The jail's `sandboxPolicy`, in the app-server's model.
fn sandbox_policy() -> Result<SandboxPolicy, SessionError> {
    closed(&json!(CODEX_SETTINGS.sandbox_policy))
}

/// Parses one app-server line as JSON and as one message of its protocol.
fn parse(line: &str) -> Result<(Value, ServerMessage), SessionError> {
    let value: Value =
        serde_json::from_str(line).map_err(|error| SessionError::Protocol(error.to_string()))?;
    let message = closed(&value)?;
    Ok((value, message))
}

/// Reads `value` as `T`.
///
/// # Errors
///
/// Returns [`SessionError::Protocol`] when `value` does not match `T`.
pub(super) fn closed<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, SessionError> {
    T::deserialize(value).map_err(|error| SessionError::Protocol(error.to_string()))
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use eawf_model::worker::{AuthSource, CacheTtl, Verdict, WorkerToHub};
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream};

    use eawf_jail::env::HubEnv;
    use eawf_store::record::LoginAuth;

    use super::{
        CONFIG_FILE, CodexRun, PROGRAM, SessionError, auth_source, drive, launch, write_home,
    };
    use crate::worker::supervise::DriverNotCertified;

    /// The app-server's output of one Run, recorded from codex 0.179.0 up
    /// to `thread/start` and shaped by its schema for the turn.
    const TURN_REPORT: &str = include_str!("../../../tests/fixtures/codex/turn-report.jsonl");

    const BUFFER: usize = 1 << 20;

    fn run() -> CodexRun {
        CodexRun {
            run: "RUN-00000001".parse().unwrap(),
            auth: LoginAuth::Subscription,
            model: "gpt-5.5".to_owned(),
            effort: "high".to_owned(),
            cwd: PathBuf::from("worktree"),
            prompt: "Work on Task DEMO-0001.".to_owned(),
            developer_instructions: "Follow the rules.".to_owned(),
        }
    }

    /// The recorded turn as an app-server on the key provider plays it, one
    /// line each.
    #[cfg(target_os = "linux")]
    pub(crate) fn keyed_transcript() -> String {
        let mut lines = fixture();
        lines[2] = json!({"id": 2, "result": {"account": null, "userId": null, "requiresOpenaiAuth": false, "workspaceRouting": null}});
        lines.iter().map(|line| format!("{line}\n")).collect()
    }

    fn fixture() -> Vec<Value> {
        TURN_REPORT
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// Plays the app-server: each request of the session releases the
    /// recorded lines up to its answer, and the last answer releases the
    /// rest, after which the output ends when `ends`. Returns every line
    /// the session wrote, once it closes its side.
    async fn app_server(server: DuplexStream, lines: Vec<Value>, ends: bool) -> Vec<Value> {
        let (read, mut write) = tokio::io::split(server);
        let mut input = BufReader::new(read).lines();
        let mut sent = 0;
        let mut received = Vec::new();
        while let Ok(Some(line)) = input.next_line().await {
            let message: Value = serde_json::from_str(&line).unwrap();
            if let Some(id) = message
                .get("id")
                .filter(|_| message.get("method").is_some())
            {
                let answer = lines[sent..]
                    .iter()
                    .position(|line| line.get("id") == Some(id))
                    .map_or(lines.len(), |at| sent + at + 1);
                let last = !lines[answer..]
                    .iter()
                    .any(|line| line.get("id").is_some() && line.get("method").is_none());
                let end = if last { lines.len() } else { answer };
                for line in &lines[sent..end] {
                    write
                        .write_all(format!("{line}\n").as_bytes())
                        .await
                        .unwrap();
                }
                sent = end;
                if last && ends {
                    write.shutdown().await.unwrap();
                }
            }
            received.push(message);
        }
        received
    }

    /// What one session against the fake app-server gave.
    struct Played {
        result: Result<(), SessionError>,
        /// The lines the session wrote to the app-server.
        sent: Vec<Value>,
        /// The worker protocol lines the session wrote to the hub.
        hub: Vec<WorkerToHub>,
    }

    /// Runs one session against the fake app-server replaying `lines`,
    /// whose output stays open, with a hub that writes nothing.
    async fn play(lines: Vec<Value>) -> Played {
        play_with(lines, &[], false, false).await
    }

    /// Runs one session against the fake app-server replaying `lines`,
    /// whose output ends after them when `server_ends`, with the hub
    /// writing `hub_lines` and then closing its side when `close_hub`.
    async fn play_with(
        lines: Vec<Value>,
        hub_lines: &[&str],
        close_hub: bool,
        server_ends: bool,
    ) -> Played {
        let (client, server) = tokio::io::duplex(BUFFER);
        let (codex_out, codex_in) = tokio::io::split(client);
        let (hub, session_side) = tokio::io::duplex(BUFFER);
        let (hub_read, mut hub_write) = tokio::io::split(hub);
        for line in hub_lines {
            hub_write
                .write_all(format!("{line}\n").as_bytes())
                .await
                .unwrap();
        }
        if close_hub {
            hub_write.shutdown().await.unwrap();
        }
        let run = run();
        let (result, sent) = tokio::join!(
            drive(&run, codex_out, codex_in, session_side),
            app_server(server, lines, server_ends)
        );
        drop(hub_write);
        let mut hub = Vec::new();
        let mut read = BufReader::new(hub_read).lines();
        while let Ok(Some(line)) = read.next_line().await {
            hub.push(WorkerToHub::parse(&line).unwrap());
        }
        Played { result, sent, hub }
    }

    fn methods(sent: &[Value]) -> Vec<&str> {
        sent.iter()
            .filter_map(|line| line.get("method").and_then(Value::as_str))
            .collect()
    }

    fn params<'a>(sent: &'a [Value], method: &str) -> &'a Value {
        sent.iter()
            .find(|line| line.get("method").and_then(Value::as_str) == Some(method))
            .and_then(|line| line.get("params"))
            .unwrap()
    }

    fn reports(hub: &[WorkerToHub]) -> usize {
        hub.iter()
            .filter(|line| matches!(line, WorkerToHub::Report(_)))
            .count()
    }

    /// The fixture with the line holding `method` (a notification) or `id`
    /// (an answer) replaced by `with`.
    fn replaced(key: &str, value: &Value, with: Value) -> Vec<Value> {
        fixture()
            .into_iter()
            .map(|line| {
                if line.get(key) == Some(value) {
                    with.clone()
                } else {
                    line
                }
            })
            .collect()
    }

    #[tokio::test]
    async fn worker_codex_session_initializes_then_reads_the_login_and_starts_thread_and_turn() {
        let played = play(fixture()).await;
        played.result.unwrap();
        assert_eq!(
            methods(&played.sent),
            [
                "initialize",
                "initialized",
                "account/read",
                "thread/start",
                "turn/start"
            ]
        );
        let initialize = params(&played.sent, "initialize");
        assert_eq!(initialize["clientInfo"]["name"], "eawf");
        assert_eq!(
            initialize["clientInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        let thread = params(&played.sent, "thread/start");
        assert_eq!(
            *thread,
            json!({
                "approvalPolicy": "on-request",
                "cwd": "worktree",
                "developerInstructions": "Follow the rules.",
                "model": "gpt-5.5",
            })
        );
    }

    #[tokio::test]
    async fn worker_codex_session_hello_comes_first_with_the_login_of_account_read() {
        let played = play(fixture()).await;
        played.result.unwrap();
        let hello = if let Some(WorkerToHub::Hello(hello)) = played.hub.first() {
            hello
        } else {
            unreachable!(
                "the first hub line is not a hello: {:?}",
                played.hub.first()
            )
        };
        assert_eq!(hello.protocol, "1.0");
        assert_eq!(hello.auth_source, AuthSource::Subscription);
        assert_eq!(hello.model_applied, "gpt-5.5");
        assert_eq!(hello.effort_applied, "high");
        assert_eq!(hello.cli_version, "0.179.0");
        assert_eq!(hello.sdk_version, None);
        assert_eq!(hello.cache_ttl, CacheTtl::FiveMinutes);
        let hellos = played
            .hub
            .iter()
            .filter(|line| matches!(line, WorkerToHub::Hello(_)))
            .count();
        assert_eq!(hellos, 1);
    }

    #[test]
    fn worker_codex_session_maps_each_account_type_to_its_login_source() {
        for (account, source) in [
            (
                json!({"type": "chatgpt", "email": null, "planType": "pro"}),
                AuthSource::Subscription,
            ),
            (json!({"type": "apiKey"}), AuthSource::ApiKey),
            (json!({"type": "amazonBedrock"}), AuthSource::ThirdParty),
            (json!({"type": "gcp"}), AuthSource::ThirdParty),
        ] {
            let answer =
                json!({"account": account, "requiresOpenaiAuth": true, "workspaceRouting": null});
            assert_eq!(
                auth_source(&answer, LoginAuth::Subscription).unwrap(),
                source,
                "{account}"
            );
        }
        let unknown = json!({"account": {"type": "azure"}, "requiresOpenaiAuth": true});
        assert!(matches!(
            auth_source(&unknown, LoginAuth::Subscription),
            Err(SessionError::Protocol(_))
        ));
        let undeclared =
            json!({"account": {"type": "apiKey"}, "requiresOpenaiAuth": true, "region": "eu"});
        assert!(matches!(
            auth_source(&undeclared, LoginAuth::Subscription),
            Err(SessionError::Protocol(_))
        ));
        let keyed = json!({"account": null, "requiresOpenaiAuth": false});
        assert_eq!(
            auth_source(&keyed, LoginAuth::ApiKey).unwrap(),
            AuthSource::ApiKey
        );
        assert!(
            matches!(
                auth_source(&keyed, LoginAuth::Subscription),
                Err(SessionError::NotSignedIn)
            ),
            "a plan Run never runs on a key"
        );
        let signed_out = json!({"account": null, "requiresOpenaiAuth": true});
        assert!(matches!(
            auth_source(&signed_out, LoginAuth::ApiKey),
            Err(SessionError::NotSignedIn)
        ));
        assert!(matches!(
            auth_source(&signed_out, LoginAuth::Subscription),
            Err(SessionError::NotSignedIn)
        ));
    }

    #[tokio::test]
    async fn worker_codex_session_without_an_account_ends_before_the_hello() {
        let answer = json!({"id": 2, "result": {"account": null, "userId": null, "requiresOpenaiAuth": true, "workspaceRouting": null}});
        let played = play(replaced("id", &json!(2), answer)).await;
        assert!(matches!(played.result, Err(SessionError::NotSignedIn)));
        assert!(played.hub.is_empty(), "{:?}", played.hub);
        assert_eq!(
            methods(&played.sent),
            ["initialize", "initialized", "account/read"]
        );
    }

    #[tokio::test]
    async fn worker_codex_session_starts_the_turn_with_the_report_schema_and_the_jail_sandbox() {
        let played = play(fixture()).await;
        played.result.unwrap();
        let turn = params(&played.sent, "turn/start");
        assert_eq!(turn["threadId"], "01a29fcf-3cf1-7e71-8b43-b23e396b56ee");
        assert_eq!(turn["effort"], "high");
        assert_eq!(
            turn["input"],
            json!([{"type": "text", "text": "Work on Task DEMO-0001."}])
        );
        assert_eq!(
            turn["sandboxPolicy"],
            json!({"type": "externalSandbox", "networkAccess": "enabled"})
        );
        let schema = eawf_model::schema::render(&eawf_model::schema::schemas()["AgentReport"]);
        assert_eq!(
            turn["outputSchema"],
            serde_json::from_str::<Value>(&schema).unwrap()
        );
    }

    #[tokio::test]
    async fn worker_codex_session_forwards_every_notification_whole_after_the_hello() {
        let played = play(fixture()).await;
        played.result.unwrap();
        let notifications: Vec<Value> = fixture()
            .into_iter()
            .filter(|line| line.get("id").is_none() || line["id"] == 3)
            .collect();
        let events: Vec<&Value> = played
            .hub
            .iter()
            .filter_map(|line| match line {
                WorkerToHub::Event(event) => Some(&event.payload),
                WorkerToHub::Hello(_)
                | WorkerToHub::GuardJudge(_)
                | WorkerToHub::ToolCall(_)
                | WorkerToHub::Report(_) => None,
            })
            .collect();
        assert_eq!(events, notifications.iter().collect::<Vec<_>>());
        assert!(matches!(played.hub.first(), Some(WorkerToHub::Hello(_))));
        let thread_started = events
            .iter()
            .find(|event| event["method"] == "thread/started")
            .unwrap();
        assert_eq!(
            thread_started["params"]["thread"]["id"],
            "01a29fcf-3cf1-7e71-8b43-b23e396b56ee"
        );
    }

    #[tokio::test]
    async fn worker_codex_session_parses_the_final_answer_as_the_report() {
        let played = play(fixture()).await;
        played.result.unwrap();
        let report = if let Some(WorkerToHub::Report(report)) = played.hub.last() {
            report
        } else {
            unreachable!("the last hub line is not a report: {:?}", played.hub.last())
        };
        assert_eq!(report.report.verdict, Verdict::Pass);
        assert_eq!(report.report.summary, "Added the parser and its tests.");
        assert_eq!(report.report.criteria.len(), 1);
        assert_eq!(report.report.changed_paths.len(), 1);
        assert_eq!(reports(&played.hub), 1);
    }

    /// The fixture's final answer with the text `text` and the phase `phase`.
    fn final_answer(text: &str, phase: Value) -> Vec<Value> {
        let mut lines = fixture();
        let line = lines
            .iter_mut()
            .find(|line| line["params"]["item"]["id"] == "item-3")
            .unwrap();
        line["params"]["item"]["text"] = json!(text);
        line["params"]["item"]["phase"] = phase;
        lines
    }

    #[tokio::test]
    async fn worker_codex_session_ends_without_a_report_when_the_final_message_is_no_report() {
        for text in ["", "Done.", "{}", r#"{"verdict": "pass"}"#] {
            let played = play(final_answer(text, json!("final_answer"))).await;
            assert!(
                matches!(played.result, Err(SessionError::Report(_))),
                "{text:?}: {:?}",
                played.result
            );
            assert_eq!(reports(&played.hub), 0, "{text:?}");
        }
    }

    #[tokio::test]
    async fn worker_codex_session_prefers_the_declared_final_answer_to_a_later_message() {
        let mut lines = fixture();
        let at = lines
            .iter()
            .position(|line| line["method"] == "turn/completed")
            .unwrap();
        let mut later = lines[at - 1].clone();
        later["params"]["item"]["id"] = json!("item-4");
        later["params"]["item"]["text"] = json!("One more thing.");
        later["params"]["item"]["phase"] = json!("commentary");
        lines.insert(at, later);
        let played = play(lines).await;
        played.result.unwrap();
        assert_eq!(reports(&played.hub), 1);
    }

    #[tokio::test]
    async fn worker_codex_session_takes_the_last_message_when_none_is_declared_final() {
        let played = play(final_answer(&final_text(), Value::Null)).await;
        played.result.unwrap();
        assert_eq!(reports(&played.hub), 1);
    }

    fn final_text() -> String {
        fixture()
            .iter()
            .find(|line| line["params"]["item"]["id"] == "item-3")
            .and_then(|line| line["params"]["item"]["text"].as_str())
            .unwrap()
            .to_owned()
    }

    #[tokio::test]
    async fn worker_codex_session_ends_without_a_report_when_the_turn_fails() {
        let mut lines = fixture();
        let completed = lines.last_mut().unwrap();
        completed["params"]["turn"]["status"] = json!("failed");
        completed["params"]["turn"]["error"] =
            json!({"message": "unauthorized", "codexErrorInfo": "unauthorized"});
        let played = play(lines).await;
        assert!(
            matches!(
                &played.result,
                Err(SessionError::TurnEnded { status: "failed", message }) if message == "unauthorized"
            ),
            "{:?}",
            played.result
        );
        assert_eq!(reports(&played.hub), 0);
    }

    #[tokio::test]
    async fn worker_codex_session_ignores_another_thread_turn_completing() {
        let mut lines = fixture();
        let mut other = lines.last().unwrap().clone();
        other["params"]["threadId"] = json!("01a29fff-0000-7000-8000-000000000000");
        let at = lines.len() - 1;
        lines.insert(at, other);
        let played = play(lines).await;
        played.result.unwrap();
        assert_eq!(reports(&played.hub), 1);
    }

    #[tokio::test]
    async fn worker_codex_session_ends_closed_when_the_app_server_stops_mid_turn() {
        let mut lines = fixture();
        lines.truncate(lines.len() - 1);
        let played = play_with(lines, &[], false, true).await;
        assert!(
            matches!(
                played.result,
                Err(SessionError::Closed {
                    during: "during the turn"
                })
            ),
            "{:?}",
            played.result
        );
        assert_eq!(reports(&played.hub), 0);
        let silent = play_with(Vec::new(), &[], false, true).await;
        assert!(
            matches!(
                silent.result,
                Err(SessionError::Closed {
                    during: "initialize"
                })
            ),
            "{:?}",
            silent.result
        );
        assert!(silent.hub.is_empty());
    }

    #[tokio::test]
    async fn worker_codex_session_stops_when_the_hub_closes_its_side_or_cancels() {
        let mut lines = fixture();
        lines.truncate(lines.len() - 1);
        let closed = play_with(lines.clone(), &[], true, false).await;
        closed.result.unwrap();
        assert_eq!(reports(&closed.hub), 0);
        let cancelled = play_with(
            lines,
            &[
                r#"{"kind":"steer","priority":"next","text":"Go on."}"#,
                r#"{"kind":"cancel"}"#,
            ],
            false,
            false,
        )
        .await;
        cancelled.result.unwrap();
        assert_eq!(reports(&cancelled.hub), 0);
        assert!(matches!(cancelled.hub.first(), Some(WorkerToHub::Hello(_))));
    }

    #[tokio::test]
    async fn worker_codex_session_answers_an_app_server_request_with_an_error() {
        let mut lines = fixture();
        let at = lines.len() - 1;
        lines.insert(
            at,
            json!({"id": "srv-1", "method": "item/unknown/request", "params": {}}),
        );
        let played = play(lines).await;
        played.result.unwrap();
        let answer = played
            .sent
            .iter()
            .find(|line| line["id"] == "srv-1")
            .unwrap();
        assert_eq!(answer["error"]["code"], -32601);
        assert!(answer.get("result").is_none());
    }

    #[tokio::test]
    async fn worker_codex_session_ends_refused_when_a_request_is_answered_with_an_error() {
        let error = json!({"id": 3, "error": {"code": -32600, "message": "model not found"}});
        let played = play(replaced("id", &json!(3), error)).await;
        assert!(
            matches!(
                &played.result,
                Err(SessionError::Refused { method: "thread/start", code: -32600, message })
                    if message == "model not found"
            ),
            "{:?}",
            played.result
        );
        assert!(played.hub.is_empty());
    }

    #[tokio::test]
    async fn worker_codex_session_refuses_a_line_outside_the_app_server_protocol() {
        for line in [
            json!({"unknown": true}),
            json!({"id": 1, "result": {"userAgent": "x"}}),
        ] {
            let played = play(replaced("id", &json!(1), line.clone())).await;
            assert!(
                matches!(played.result, Err(SessionError::Protocol(_))),
                "{line}: {:?}",
                played.result
            );
        }
        let lines = replaced(
            "id",
            &json!(3),
            json!({"id": 3, "result": {"model": "gpt-5.5"}}),
        );
        let played = play(lines).await;
        assert!(matches!(played.result, Err(SessionError::Protocol(_))));
    }

    #[test]
    fn worker_codex_session_private_home_turns_project_docs_memories_hooks_and_plugins_off() {
        let home = tempfile::tempdir().unwrap();
        write_home(home.path(), LoginAuth::Subscription).unwrap();
        let config = fs::read_to_string(home.path().join(CONFIG_FILE)).unwrap();
        let mut table = String::new();
        let mut settings = Vec::new();
        for line in config.lines().filter(|line| !line.is_empty()) {
            if let Some(name) = line
                .strip_prefix('[')
                .and_then(|line| line.strip_suffix(']'))
            {
                table = format!("{name}.");
            } else {
                settings.push(format!("{table}{line}"));
            }
        }
        for setting in [
            "project_doc_max_bytes = 0",
            "features.memories = false",
            "features.hooks = false",
            "features.plugins = false",
            "features.remote_plugin = false",
        ] {
            assert!(
                settings.iter().any(|line| line == setting),
                "{setting}: {settings:?}"
            );
        }
        assert!(
            settings
                .iter()
                .all(|line| line == "project_doc_max_bytes = 0"
                    || (line.starts_with("features.") && line.ends_with(" = false"))),
            "{settings:?}"
        );
    }

    /// Puts a link, then a named pipe, in place of the file, as a Run may.
    #[cfg(unix)]
    #[test]
    fn run_home_file_config_replaces_a_link_and_a_pipe() {
        let root = tempfile::tempdir().unwrap();
        let (home, target) = (root.path().join("home"), root.path().join("target"));
        std::fs::create_dir(&home).unwrap();
        std::fs::write(&target, "kept").unwrap();
        let file = home.join(CONFIG_FILE);
        for pipe in [false, true] {
            if pipe {
                std::fs::remove_file(&file).unwrap();
                let made = std::process::Command::new("mkfifo")
                    .arg(&file)
                    .status()
                    .unwrap();
                assert!(made.success());
            } else {
                std::os::unix::fs::symlink(&target, &file).unwrap();
            }
            let (done, written) = std::sync::mpsc::channel();
            let folder = home.clone();
            std::thread::spawn(move || done.send(write_home(&folder, LoginAuth::ApiKey)));

            // A write that opened the pipe would wait for a reader.
            written
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap()
                .unwrap();

            assert!(
                std::fs::symlink_metadata(&file).unwrap().is_file(),
                "{pipe}"
            );
            assert_eq!(std::fs::read_to_string(&target).unwrap(), "kept", "{pipe}");
            assert_eq!(std::fs::read_dir(&home).unwrap().count(), 1, "{pipe}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn run_home_file_config_is_whole_while_it_is_written_again() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let home = tempfile::tempdir().unwrap();
        let folder = home.path();
        write_home(folder, LoginAuth::ApiKey).unwrap();
        let file = folder.join(CONFIG_FILE);
        let whole = std::fs::read(&file).unwrap();
        let over = AtomicBool::new(false);
        let torn = std::thread::scope(|scope| {
            let reader = scope.spawn(|| {
                let mut torn = 0;
                while !over.load(Ordering::SeqCst) {
                    torn += u32::from(std::fs::read(&file).ok().as_ref() != Some(&whole));
                }
                torn
            });
            let written: Vec<_> = (0..500)
                .map(|_| write_home(folder, LoginAuth::ApiKey))
                .collect();
            over.store(true, Ordering::SeqCst);
            assert!(written.iter().all(Result::is_ok), "{written:?}");
            reader.join()
        });
        assert_eq!(torn.ok(), Some(0));
    }

    #[test]
    fn worker_codex_session_private_home_names_the_key_provider_on_an_api_key_only() {
        let written = |auth| {
            let home = tempfile::tempdir().unwrap();
            write_home(home.path(), auth).unwrap();
            fs::read_to_string(home.path().join(CONFIG_FILE)).unwrap()
        };
        assert_eq!(written(LoginAuth::Subscription), super::CONFIG);
        assert_eq!(
            written(LoginAuth::ApiKey),
            format!(
                "model_provider = \"eawf_api_key\"\n{}\n[model_providers.eawf_api_key]\n\
                 name = \"OpenAI\"\nbase_url = \"https://api.openai.com/v1\"\n\
                 wire_api = \"responses\"\nenv_key = \"OPENAI_API_KEY\"\n\n\
                 [shell_environment_policy]\nexclude = [\"OPENAI_API_KEY\"]\n",
                super::CONFIG
            )
        );
    }

    #[test]
    fn worker_codex_session_key_provider_is_a_host_a_codex_run_reaches() {
        use eawf_jail::proxy::host::Host;
        use eawf_jail::proxy::rules::{EgressRules, Grants, ResearchQuota, Verdict};

        struct Nothing;
        impl Grants for Nothing {
            fn is_granted(&self, _: &Host, _: u16) -> bool {
                false
            }
        }

        let host = super::API_URL
            .strip_prefix("https://")
            .and_then(|rest| rest.split('/').next())
            .unwrap();
        let host = Host::parse(host).unwrap();
        let binding = eawf_model::run::RunBinding::Task("ABC-0001".parse().unwrap());
        for profile in [
            eawf_jail::policy::Profile::Strict,
            eawf_jail::policy::Profile::Standard,
            eawf_jail::policy::Profile::Trusting,
        ] {
            let policy = eawf_jail::policy::JailPolicy::compile(
                profile,
                eawf_jail::activity::Activity::Implement,
                &binding,
            );
            let rules = EgressRules::new(&policy, eawf_jail::provider::Provider::Codex, []);
            let decision = rules
                .decide(&host, 443, &Nothing, &ResearchQuota::default())
                .unwrap();
            assert!(
                matches!(decision.verdict, Verdict::Allow(_)),
                "{profile:?}: {decision:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn worker_codex_session_private_home_leaves_the_bound_login_unopened() {
        use std::os::unix::fs::PermissionsExt as _;

        let home = tempfile::tempdir().unwrap();
        let login = home.path().join("auth.json");
        fs::write(&login, "{\"tokens\": \"held\"}").unwrap();
        fs::set_permissions(&login, fs::Permissions::from_mode(0o000)).unwrap();
        write_home(home.path(), LoginAuth::Subscription).unwrap();
        let mut names: Vec<String> = fs::read_dir(home.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        assert_eq!(names, ["auth.json", "config.toml"]);
        let metadata = fs::metadata(&login).unwrap();
        assert_eq!(metadata.permissions().mode() & 0o777, 0o000);
        fs::set_permissions(&login, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            fs::read_to_string(&login).unwrap(),
            "{\"tokens\": \"held\"}"
        );
    }

    /// A hub environment whose `PATH` lists `folders` in order.
    fn on_path(folders: &[&Path]) -> HubEnv {
        let path = std::env::join_paths(folders).unwrap();
        [("PATH".into(), path)].into_iter().collect()
    }

    #[test]
    fn codex_launch_resolves_codex_on_the_hub_path_and_refuses_without_one() {
        let root = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(root.path()).unwrap();
        let [empty, first, second] = ["empty", "first", "second"].map(|name| base.join(name));
        for folder in [&empty, &first, &second] {
            fs::create_dir_all(folder).unwrap();
        }
        fs::write(first.join(PROGRAM), "").unwrap();
        fs::write(second.join(PROGRAM), "").unwrap();
        // The tests run in the crate folder, from which this climbs to the
        // root, so the relative folder does hold a codex.
        let relative = std::env::current_dir()
            .unwrap()
            .ancestors()
            .skip(1)
            .map(|_| "..")
            .collect::<PathBuf>()
            .join(
                first
                    .strip_prefix(first.ancestors().last().unwrap())
                    .unwrap(),
            );
        #[cfg(unix)]
        assert!(relative.join(PROGRAM).is_file(), "{}", relative.display());

        let program = launch(&on_path(&[&relative, &empty, &first, &second])).unwrap();
        assert_eq!(program.program, first.join(PROGRAM).as_os_str());
        assert_eq!(
            program.args,
            ["app-server", "--listen", "stdio://", "--strict-config"]
        );
        assert_eq!(program.folders, std::slice::from_ref(&first));
        assert!(program.contract.is_none());

        let refused = Err(DriverNotCertified { driver: "codex" });
        assert_eq!(launch(&on_path(&[&empty])), refused);
        assert_eq!(launch(&on_path(&[&relative])), refused);
        assert_eq!(launch(&HubEnv::new()), refused);
    }

    #[cfg(unix)]
    #[test]
    fn codex_launch_starts_the_file_a_link_on_the_path_names() {
        let root = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(root.path()).unwrap();
        let [bin, release] = ["bin", "release"].map(|name| base.join(name));
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&release).unwrap();
        fs::write(release.join("codex-0.179.0"), "").unwrap();
        std::os::unix::fs::symlink(release.join("codex-0.179.0"), bin.join(PROGRAM)).unwrap();

        let program = launch(&on_path(&[&bin])).unwrap();
        assert_eq!(program.program, release.join("codex-0.179.0").as_os_str());
        assert_eq!(program.folders, [release]);
    }

    /// Codex's npm package below the prefix `prefix`, linked from its
    /// `bin`, with the platform package in the `node_modules` of `holder`,
    /// a path below the prefix's `lib`. Returns the npm package's folder
    /// and the platform package's.
    #[cfg(unix)]
    fn npm_install(prefix: &Path, holder: &str) -> (PathBuf, PathBuf) {
        let lib = prefix.join("lib");
        let package = lib.join("node_modules/@openai/codex");
        let platform = super::platform_name();
        let platform = lib.join(holder).join("node_modules").join(platform);
        fs::create_dir_all(package.join("bin")).unwrap();
        fs::create_dir_all(&platform).unwrap();
        fs::create_dir_all(prefix.join("bin")).unwrap();
        let script = package.join("bin/codex.js");
        fs::write(&script, "").unwrap();
        std::os::unix::fs::symlink(&script, prefix.join("bin/codex")).unwrap();
        (package, platform)
    }

    #[cfg(unix)]
    #[test]
    fn codex_launch_shows_an_npm_install_its_packages_and_node() {
        let root = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(root.path()).unwrap();
        let node = base.join("node-v24/bin");
        fs::create_dir_all(&node).unwrap();
        fs::write(node.join("node"), "").unwrap();

        let nested = base.join("nested");
        let (package, platform) = npm_install(&nested, "node_modules/@openai/codex");
        assert!(platform.starts_with(&package));
        let program = launch(&on_path(&[&nested.join("bin"), &node])).unwrap();
        assert_eq!(program.program, package.join("bin/codex.js").as_os_str());
        assert_eq!(program.folders, [package.clone(), node.clone()]);
        // With no node found, the jail's own PATH may still hold one.
        let program = launch(&on_path(&[&nested.join("bin")])).unwrap();
        assert_eq!(program.folders, [package]);

        let hoisted = base.join("hoisted");
        let (package, platform) = npm_install(&hoisted, "");
        let program = launch(&on_path(&[&hoisted.join("bin"), &node])).unwrap();
        assert_eq!(program.program, package.join("bin/codex.js").as_os_str());
        assert_eq!(program.folders, [package, platform, node]);
    }

    #[cfg(unix)]
    #[test]
    fn codex_launch_shows_a_script_outside_the_npm_package_its_own_folder_only() {
        let root = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(root.path()).unwrap();
        let bin = home.join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(bin.join("codex.js"), "").unwrap();
        std::os::unix::fs::symlink(bin.join("codex.js"), bin.join("codex")).unwrap();

        let program = launch(&on_path(&[&bin])).unwrap();
        assert_eq!(program.folders, [bin]);
    }

    /// A fake app-server for the supervisor: it refuses to start without
    /// the private home's configuration, answers each request of the
    /// session with its part of the fixture `$1`, then reads until its
    /// input closes.
    #[cfg(target_os = "linux")]
    pub(crate) const FAKE_APP_SERVER: &str = r#"
f="$1"
[ -f "$CODEX_HOME/config.toml" ] || exit 3
emit() {
    n=0
    while IFS= read -r x; do
        n=$((n + 1))
        if [ "$n" -ge "$1" ] && [ "$n" -le "$2" ]; then printf '%s\n' "$x"; fi
    done < "$f"
}
read -r l; emit 1 2
read -r l
read -r l; emit 3 3
read -r l; emit 4 5
read -r l; emit 6 999
while read -r l; do :; done
"#;

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_codex_session_under_the_supervisor_records_hello_session_and_report()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::worker::supervise::tests::Fixture;
        use crate::worker::supervise::{Launcher, WorkerProgram};

        let transcript = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/codex/turn-report.jsonl");
        let launcher = Launcher::Program(WorkerProgram {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                FAKE_APP_SERVER.into(),
                "sh".into(),
                transcript.into_os_string(),
            ],
            folders: Vec::new(),
            contract: None,
        });
        let user_layer = "schema_version = \"2.0\"\n[accounts.codex]\nauth = \"subscription\"\n";
        let fixture = Fixture::with(launcher, user_layer, |workers| {
            workers.certified = vec![eawf_config::model::Provider::Codex];
            let store = workers.operator_home.join(".codex");
            fs::create_dir_all(&store).unwrap();
            fs::write(store.join("auth.json"), "{}").unwrap();
        })
        .await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        let launch = fixture.of("run.launch", &run)?;
        assert_eq!(launch[0]["provider"], "codex", "{launch:?}");
        let sessions = fixture.of("run.session", &run)?;
        assert_eq!(sessions.len(), 1, "{sessions:?}");
        assert_eq!(
            sessions[0]["provider_session"],
            "01a29fcf-3cf1-7e71-8b43-b23e396b56ee"
        );
        let hello = fixture
            .of("run.phase", &run)?
            .into_iter()
            .find(|phase| phase["phase"] == "hello")
            .ok_or("no hello phase")?;
        assert_eq!(hello["hello"]["auth_source"], "subscription", "{hello}");
        assert_eq!(hello["hello"]["model_applied"], "gpt-5.5", "{hello}");
        assert_eq!(hello["hello"]["cli_version"], "0.179.0", "{hello}");
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn worker_codex_session_on_an_api_key_passes_the_key_by_environment_only()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::worker::supervise::tests::Fixture;
        use crate::worker::supervise::{Launcher, WorkerProgram};

        const KEY: &str = "a-dummy-key-for-this-test";

        let root = tempfile::tempdir()?;
        let marks = fs::canonicalize(root.path())?;
        let transcript = marks.join("transcript.jsonl");
        fs::write(&transcript, keyed_transcript())?;
        // The program's own look at its login, then the recorded session.
        let script = format!(
            "cp \"$CODEX_HOME/config.toml\" '{marks}/config.toml'\n\
             ls -a \"$CODEX_HOME\" > '{marks}/home.txt'\n\
             [ \"$OPENAI_API_KEY\" = '{KEY}' ] || exit 4\n\
             {FAKE_APP_SERVER}",
            marks = marks.display()
        );
        let launcher = Launcher::Program(WorkerProgram {
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                script.into(),
                "sh".into(),
                transcript.into_os_string(),
            ],
            folders: Vec::new(),
            contract: None,
        });
        let user_layer = "schema_version = \"2.0\"\n[accounts.codex]\nauth = \"api_key\"\n";
        let fixture = Fixture::with(launcher, user_layer, |workers| {
            workers.certified = vec![eawf_config::model::Provider::Codex];
            workers.env.insert("OPENAI_API_KEY".into(), KEY.into());
        })
        .await?;
        let run = fixture.run().await?;

        let ended = fixture.ended(&run).await?;
        assert_eq!(ended["status"], "COMPLETED", "{ended}");
        let phases = fixture.of("run.phase", &run)?;
        let hello = phases.iter().find(|phase| phase["phase"] == "hello");
        assert_eq!(
            hello.map(|phase| &phase["hello"]["auth_source"]),
            Some(&json!("api_key"))
        );
        let config = fs::read_to_string(marks.join("config.toml"))?;
        assert!(
            config.starts_with("model_provider = \"eawf_api_key\""),
            "{config}"
        );
        assert!(!config.contains(KEY));
        assert!(!fs::read_to_string(marks.join("home.txt"))?.contains("auth.json"));
        for record in fixture.records()? {
            assert!(!record.to_string().contains(KEY), "{}", record["kind"]);
        }
        Ok(())
    }
}
