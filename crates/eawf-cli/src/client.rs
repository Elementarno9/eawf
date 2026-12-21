//! The blocking hub client: one connection to the hub's endpoint,
//! newline-delimited JSON-RPC 2.0 frames, a protocol check on connect, and
//! only the operations of the compiled index.
//!
//! The client connects and never starts the hub: on Linux and macOS the
//! supervisor listens on the socket and starts the hub on the first
//! connection, so a socket nobody listens on means no supervisor. On
//! Windows the client opens the instance's named pipe and checks that the
//! current user owns it before the first frame; no pipe means no hub.

use std::fmt;
use std::io::{self, BufRead, BufReader, ErrorKind, Write};
use std::time::Duration;

use eawf_layout::Endpoint;
use eawf_model::error::DomainError;
use eawf_model::operations::{OPERATIONS, Operation};
use eawf_model::protocol::{HubExecutable, PROTOCOL, PingParams};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::decode::{self, Answer, DecodeError, Reply};

/// How long the client waits for the hub to take or answer a frame.
pub const ANSWER_TIMEOUT: Duration = Duration::from_secs(30);

/// The operation the client sends first on every connection.
const PING: &str = "daemon.ping";

/// The JSON-RPC code the hub sends, with a `null` id, to a peer of another
/// user before it closes the connection.
const UNAUTHORIZED: i64 = -32000;

#[cfg(unix)]
type Stream = std::os::unix::net::UnixStream;

#[cfg(windows)]
type Stream = pipe::PipeStream;

/// Returns the operation of the compiled index named `name`, or `None` for
/// a name the index does not hold.
#[must_use]
pub fn operation(name: &str) -> Option<&'static Operation> {
    OPERATIONS.iter().find(|operation| operation.name == name)
}

/// An open connection to a hub that speaks this client's protocol major.
#[derive(Debug)]
pub struct Client {
    stream: BufReader<Stream>,
    next_id: u64,
    hub_executable: Option<HubExecutable>,
}

/// A successful answer to one operation.
#[derive(Debug, Clone, PartialEq)]
pub struct Answered {
    /// The JSON-RPC request id the hub answered.
    pub id: u64,
    /// The typed result.
    pub answer: Answer,
}

/// Why an operation has no successful answer.
#[derive(Debug)]
pub enum ClientError {
    /// Nothing listens on the hub's endpoint, so no supervisor runs it.
    Unsupervised(io::Error),
    /// The short-root folder of the hub socket is not private to this
    /// user, so nothing was sent through it.
    SocketFolder(eawf_layout::SocketFolderError),
    /// The hub took no frame or sent no answer within [`ANSWER_TIMEOUT`],
    /// or closed the connection first.
    Unreachable(io::Error),
    /// The hub refused the connection because it runs for another user;
    /// the hub's message names both users.
    Unauthorized(String),
    /// The hub speaks another protocol major.
    ProtocolMismatch {
        /// The id of the ping the hub answered.
        id: u64,
        /// The protocol the hub speaks, `<major>.<minor>`.
        hub: String,
    },
    /// The operation is not in the compiled index; nothing was sent.
    UnknownOperation(String),
    /// The hub refused the operation.
    Refused {
        /// The id of the refused request.
        id: u64,
        /// The refused operation.
        operation: &'static str,
        /// The refusals; never empty.
        errors: Vec<DomainError>,
    },
    /// The hub answered with a JSON-RPC error, such as -32600 for a frame
    /// over its size cap.
    Rpc {
        /// The id the error names; `None` when the hub could not read one.
        id: Option<u64>,
        /// The JSON-RPC error code.
        code: i64,
        /// The hub's message.
        message: String,
    },
    /// The hub's frame is not a JSON-RPC 2.0 response to the request sent.
    Frame(String),
    /// The result is not the operation's result type.
    Decode {
        /// The id of the answered request.
        id: u64,
        /// What the decode refused.
        source: DecodeError,
    },
}

impl ClientError {
    /// Returns the JSON-RPC request id the hub answered, or `None` when it
    /// sent no answer tied to a request.
    #[must_use]
    pub const fn correlation_id(&self) -> Option<u64> {
        match self {
            Self::ProtocolMismatch { id, .. }
            | Self::Refused { id, .. }
            | Self::Decode { id, .. } => Some(*id),
            Self::Rpc { id, .. } => *id,
            Self::Unsupervised(_)
            | Self::SocketFolder(_)
            | Self::Unreachable(_)
            | Self::Unauthorized(_)
            | Self::UnknownOperation(_)
            | Self::Frame(_) => None,
        }
    }
}

/// Returns the major part of a `<major>.<minor>` protocol version.
fn major(protocol: &str) -> &str {
    protocol
        .split_once('.')
        .map_or(protocol, |(major, _)| major)
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupervised(error) => write!(f, "hub not supervised: {error}"),
            Self::SocketFolder(error) => write!(f, "cannot trust the hub socket: {error}"),
            Self::Unreachable(error) => write!(f, "hub did not answer: {error}"),
            Self::Unauthorized(message) => write!(f, "cannot attach to the hub: {message}"),
            Self::ProtocolMismatch { hub, .. } => write!(
                f,
                "hub speaks {}, this eawf {}",
                major(hub),
                major(PROTOCOL)
            ),
            Self::UnknownOperation(name) => {
                write!(f, "{name} is not an operation of the hub's index")
            }
            Self::Refused {
                operation, errors, ..
            } => write!(f, "{operation} refused with {} errors", errors.len()),
            Self::Rpc { code, message, .. } => {
                write!(f, "hub answered JSON-RPC error {code}: {message}")
            }
            Self::Frame(reason) => write!(f, "hub sent an unreadable frame: {reason}"),
            Self::Decode { source, .. } => source.fmt(f),
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unsupervised(error) | Self::Unreachable(error) => Some(error),
            Self::Decode { source, .. } => Some(source),
            Self::SocketFolder(error) => Some(error),
            Self::Unauthorized(_)
            | Self::ProtocolMismatch { .. }
            | Self::UnknownOperation(_)
            | Self::Refused { .. }
            | Self::Rpc { .. }
            | Self::Frame(_) => None,
        }
    }
}

/// The only `jsonrpc` value of a frame.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum Version {
    #[serde(rename = "2.0")]
    V2,
}

#[derive(Serialize)]
struct Request<'a, P> {
    jsonrpc: Version,
    id: u64,
    method: &'a str,
    params: &'a P,
}

/// A response frame; exactly one of `result` and `error` is present.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Response {
    #[serde(rename = "jsonrpc")]
    _jsonrpc: Version,
    id: Option<u64>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<RpcError>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RpcError {
    code: i64,
    message: String,
    #[serde(default, rename = "data")]
    _data: Option<Value>,
}

impl Client {
    /// Connects to the hub at `endpoint` and checks its protocol with one
    /// `daemon.ping`; a higher minor of the same major is accepted.
    ///
    /// A socket on Windows and a named pipe on Linux or macOS have no
    /// client: they fail as [`ClientError::Unreachable`].
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::Unsupervised`] when nothing listens on the
    /// socket or no pipe of the instance exists,
    /// [`ClientError::Unauthorized`] when another user owns the pipe,
    /// [`ClientError::ProtocolMismatch`] when the hub speaks another major,
    /// and any error of [`Client::call`] for the ping itself.
    pub fn connect(endpoint: &Endpoint) -> Result<Self, ClientError> {
        let stream = open(endpoint)?;
        let mut client = Self {
            stream: BufReader::new(stream),
            next_id: 1,
            hub_executable: None,
        };
        let (id, result) = client.exchange(PING, &PingParams {})?;
        match decode::decode_ping(result).map_err(|source| ClientError::Decode { id, source })? {
            Reply::Ok(ping)
                if decode::protocol_major(&ping.protocol) == decode::protocol_major(PROTOCOL) =>
            {
                client.hub_executable = ping.executable;
                Ok(client)
            }
            Reply::Ok(ping) => Err(ClientError::ProtocolMismatch {
                id,
                hub: ping.protocol,
            }),
            Reply::Refused(errors) => Err(ClientError::Refused {
                id,
                operation: PING,
                errors,
            }),
        }
    }

    /// Returns the executable the hub was started from, as its connect
    /// ping named it; `None` when the hub named none.
    #[must_use]
    pub const fn hub_executable(&self) -> Option<&HubExecutable> {
        self.hub_executable.as_ref()
    }

    /// Sends one operation of the compiled index and decodes its result.
    ///
    /// `params` is the operation's request; it is sent as given.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::UnknownOperation`], sending nothing, when
    /// `operation` is not in the index; [`ClientError::Refused`] for a
    /// domain refusal; [`ClientError::Unauthorized`] when the hub runs for
    /// another user; [`ClientError::Rpc`] for any other JSON-RPC error;
    /// [`ClientError::Unreachable`] when the hub does not answer in time;
    /// [`ClientError::Frame`] for a frame that is not the response to this
    /// request; and [`ClientError::Decode`] for a result that is not the
    /// operation's result type.
    pub fn call<P: Serialize>(
        &mut self,
        operation: &str,
        params: &P,
    ) -> Result<Answered, ClientError> {
        let operation = self::operation(operation)
            .ok_or_else(|| ClientError::UnknownOperation(operation.to_owned()))?;
        let (id, result) = self.exchange(operation.name, params)?;
        match decode::decode(operation, result) {
            Ok(Reply::Ok(answer)) => Ok(Answered { id, answer }),
            Ok(Reply::Refused(errors)) => Err(ClientError::Refused {
                id,
                operation: operation.name,
                errors,
            }),
            Err(source) => Err(ClientError::Decode { id, source }),
        }
    }

    /// Writes one request frame and reads the response to it, returning the
    /// request id and the raw result.
    ///
    /// A hub that refuses a connection or an oversized frame writes one
    /// error frame and closes, so a write that fails still reads the frame
    /// the hub may have left before it closed.
    fn exchange<P: Serialize>(
        &mut self,
        method: &'static str,
        params: &P,
    ) -> Result<(u64, Value), ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request {
            jsonrpc: Version::V2,
            id,
            method,
            params,
        };
        let mut frame = serde_json::to_vec(&request)
            .map_err(|error| ClientError::Frame(format!("request not serializable: {error}")))?;
        frame.push(b'\n');
        let stream = self.stream.get_mut();
        let written = stream.write_all(&frame).and_then(|()| stream.flush());

        let mut line = String::new();
        let read = self.stream.read_line(&mut line);
        let line = match (written, read) {
            (_, Ok(read)) if read > 0 => line,
            (Err(error), _) | (Ok(()), Err(error)) => return Err(ClientError::Unreachable(error)),
            (Ok(()), Ok(_)) => {
                return Err(ClientError::Unreachable(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "the hub closed the connection before it answered",
                )));
            }
        };
        let response: Response =
            serde_json::from_str(&line).map_err(|error| ClientError::Frame(error.to_string()))?;
        match (response.result, response.error) {
            (Some(result), None) if response.id == Some(id) => Ok((id, result)),
            (None, Some(error)) if response.id.is_none_or(|answered| answered == id) => {
                Err(if error.code == UNAUTHORIZED {
                    ClientError::Unauthorized(error.message)
                } else {
                    ClientError::Rpc {
                        id: response.id,
                        code: error.code,
                        message: error.message,
                    }
                })
            }
            (Some(_), Some(_)) | (None, None) => Err(ClientError::Frame(
                "a response holds exactly one of result and error".to_owned(),
            )),
            (Some(_), None) | (None, Some(_)) => Err(ClientError::Frame(format!(
                "the response names id {:?}, the request {id}",
                response.id
            ))),
        }
    }
}

/// Maps the failure to open the endpoint: nothing to connect to means no
/// supervisor, anything else an unreachable hub.
fn unconnected(error: io::Error) -> ClientError {
    if error.kind() == ErrorKind::NotFound || error.kind() == ErrorKind::ConnectionRefused {
        ClientError::Unsupervised(error)
    } else {
        ClientError::Unreachable(error)
    }
}

/// Opens the stream to `endpoint` with [`ANSWER_TIMEOUT`] on both
/// directions.
fn open(endpoint: &Endpoint) -> Result<Stream, ClientError> {
    match endpoint {
        #[cfg(unix)]
        Endpoint::Socket(path) => {
            let stream = eawf_layout::connect_socket(path).map_err(|error| match error {
                eawf_layout::SocketConnectError::Folder(folder) => {
                    ClientError::SocketFolder(folder)
                }
                eawf_layout::SocketConnectError::Connect(error) => unconnected(error),
            })?;
            stream
                .set_read_timeout(Some(ANSWER_TIMEOUT))
                .and_then(|()| stream.set_write_timeout(Some(ANSWER_TIMEOUT)))
                .map_err(ClientError::Unreachable)?;
            Ok(stream)
        }
        #[cfg(windows)]
        Endpoint::Socket(_) => Err(ClientError::Unreachable(io::Error::new(
            ErrorKind::Unsupported,
            "this system has no Unix socket client",
        ))),
        #[cfg(unix)]
        Endpoint::Pipe(_) => Err(ClientError::Unreachable(io::Error::new(
            ErrorKind::Unsupported,
            "this system has no named pipe client",
        ))),
        #[cfg(windows)]
        Endpoint::Pipe(pipe) => pipe::open(pipe),
    }
}

/// The client end of the hub's named pipe on Windows.
#[cfg(windows)]
mod pipe {
    use std::fs::{File, OpenOptions};
    use std::io::{self, ErrorKind, Read, Write};
    use std::os::windows::io::AsHandle as _;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    use eawf_layout::Pipe;
    use eawf_platform::pipe::{check_owner, is_busy, wait};
    use eawf_platform::sid::{current_user_sid, object_owner_sid};

    use super::{ANSWER_TIMEOUT, ClientError, unconnected};

    /// Opens the pipe of the instance for the current user, waiting with
    /// `WaitNamedPipe` up to [`ANSWER_TIMEOUT`] while every pipe instance
    /// is busy, and checks the pipe's owner before anything is sent.
    ///
    /// Pipe names are machine-wide, so another user may have created the
    /// name first. A pipe that refuses reading and writing, as one created
    /// with the default descriptor by another user does, is opened to read
    /// only so its owner can still be named.
    pub(super) fn open(pipe: &Pipe) -> Result<PipeStream, ClientError> {
        let sid = current_user_sid().map_err(ClientError::Unreachable)?;
        let name = pipe.name(&sid);
        let deadline = Instant::now() + ANSWER_TIMEOUT;
        let (file, refusal) = match open_waiting(&name, deadline, true) {
            Ok(file) => (file, None),
            Err(refusal) if refusal.kind() == ErrorKind::PermissionDenied => (
                open_waiting(&name, deadline, false).map_err(unconnected)?,
                Some(refusal),
            ),
            Err(error) => return Err(unconnected(error)),
        };
        let owner = object_owner_sid(file.as_handle()).map_err(ClientError::Unreachable)?;
        check_owner(&name, &owner, &sid)
            .map_err(|foreign| ClientError::Unauthorized(foreign.to_string()))?;
        match refusal {
            None => Ok(PipeStream { file: Some(file) }),
            Some(refusal) => Err(ClientError::Unreachable(refusal)),
        }
    }

    /// Opens `name` to read, and to write when `write` is set, retrying
    /// while the pipe is busy until `deadline`.
    fn open_waiting(name: &str, deadline: Instant, write: bool) -> io::Result<File> {
        loop {
            let busy = match OpenOptions::new().read(true).write(write).open(name) {
                Ok(file) => return Ok(file),
                Err(error) if is_busy(&error) => error,
                Err(error) => return Err(error),
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(busy);
            }
            wait(name, left)?;
        }
    }

    /// A connected pipe whose reads and writes give up after
    /// [`ANSWER_TIMEOUT`], as the socket's do.
    ///
    /// A pipe opened without overlapped I/O has no timeout, so each read
    /// and write runs on its own thread; past the timeout the client stops
    /// waiting, the thread keeps the handle until the hub closes the pipe
    /// or the process ends, and every later read or write fails.
    #[derive(Debug)]
    pub(super) struct PipeStream {
        /// The pipe; `None` once a read or write timed out.
        file: Option<File>,
    }

    impl PipeStream {
        /// Runs `step` on the pipe on a thread and waits for it up to
        /// [`ANSWER_TIMEOUT`].
        fn timed<T: Send + 'static>(
            &mut self,
            step: impl FnOnce(&mut File) -> io::Result<T> + Send + 'static,
        ) -> io::Result<T> {
            let mut file = self.file.take().ok_or_else(|| {
                io::Error::new(
                    ErrorKind::NotConnected,
                    "an earlier read or write on the hub pipe timed out",
                )
            })?;
            let (sender, receiver) = mpsc::channel();
            thread::spawn(move || {
                let done = step(&mut file);
                // The receiver is gone only when the timeout has passed.
                let _ = sender.send((file, done));
            });
            let (file, done) = receiver.recv_timeout(ANSWER_TIMEOUT).map_err(|_| {
                io::Error::new(
                    ErrorKind::TimedOut,
                    format!(
                        "the hub pipe did not answer within {} s",
                        ANSWER_TIMEOUT.as_secs()
                    ),
                )
            })?;
            self.file = Some(file);
            done
        }
    }

    impl Read for PipeStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let len = buf.len();
            let bytes = self.timed(move |file| {
                let mut bytes = vec![0; len];
                let read = file.read(&mut bytes)?;
                bytes.truncate(read);
                Ok(bytes)
            })?;
            buf[..bytes.len()].copy_from_slice(&bytes);
            Ok(bytes.len())
        }
    }

    impl Write for PipeStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let bytes = buf.to_vec();
            self.timed(move |file| file.write(&bytes))
        }

        /// A byte-mode pipe keeps no buffer on the client's side.
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
}
