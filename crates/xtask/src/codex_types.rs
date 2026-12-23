//! `cargo xtask codex-types`: generates the Rust types the hub reads from
//! the committed Codex app-server schema.
//!
//! The hub parses every app-server line with closed types, but the protocol
//! declares far more than the hub uses. [`TYPES`] names each type the hub
//! reads and, per type, the fields (or union variants) that get Rust types;
//! every other field the schema declares stays a raw JSON value, and a field
//! the schema does not declare is refused. The schema subset is committed,
//! so neither this verb nor the gate needs a codex binary.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::{Map, Value};

/// The Codex version whose app-server schema is committed, as
/// `codex app-server generate-json-schema --experimental` writes it: the
/// app-server sends experimental fields on every connection, so the stable
/// schema alone refuses its answers.
pub const CODEX_VERSION: &str = "0.179.0";

/// The generated file, relative to the repository root.
pub const TYPES_FILE: &str = "crates/eawf-hub/src/worker/codex/types.rs";

/// The longest line rustfmt leaves on one line.
const MAX_WIDTH: usize = 100;

/// Arguments of `cargo xtask codex-types`.
#[derive(Debug, clap::Args)]
pub struct Args {}

/// Runs `cargo xtask codex-types`: regenerates [`TYPES_FILE`] from the
/// schema folder of [`CODEX_VERSION`] in this repository.
///
/// # Returns
///
/// Exit status 0 after writing the file, 1 when the schema cannot be read or
/// does not fit the manifest, with the reason on standard error.
pub fn run(_args: Args) -> ExitCode {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let written = generate(&schema_dir(&root)).and_then(|text| {
        let path = root.join(TYPES_FILE);
        fs::write(&path, text).map_err(|source| Error::Write { path, source })
    });
    match written {
        Ok(()) => {
            println!("codex-types: wrote {TYPES_FILE}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("codex-types: {error}");
            ExitCode::FAILURE
        }
    }
}

/// The committed schema folder of [`CODEX_VERSION`] under the repository
/// `root`.
pub fn schema_dir(root: &Path) -> PathBuf {
    root.join("crates/eawf-hub/data/codex").join(CODEX_VERSION)
}

/// The schema files the manifest reads, relative to the schema folder: the
/// subset committed for each Codex version.
pub fn schema_files() -> BTreeSet<&'static str> {
    TYPES.iter().map(|read| read.file).collect()
}

/// Who sends a method and whether it expects an answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// A request the hub sends; Codex answers it.
    ClientRequest,
    /// A notification the hub sends.
    ClientNotification,
    /// A request Codex sends; the hub answers it.
    ServerRequest,
    /// A notification Codex sends.
    ServerNotification,
}

impl Direction {
    /// The file of the full schema dump that lists this direction's
    /// methods, for example `ClientRequest.json`.
    pub fn schema_file(self) -> &'static str {
        match self {
            Self::ClientRequest => "ClientRequest.json",
            Self::ClientNotification => "ClientNotification.json",
            Self::ServerRequest => "ServerRequest.json",
            Self::ServerNotification => "ServerNotification.json",
        }
    }

    fn phrase(self) -> &'static str {
        match self {
            Self::ClientRequest => "a request the hub sends",
            Self::ClientNotification => "a notification the hub sends",
            Self::ServerRequest => "a request Codex sends",
            Self::ServerNotification => "a notification Codex sends",
        }
    }
}

/// One app-server method the hub speaks.
#[derive(Debug)]
pub struct Method {
    /// The name of the generated constant in the `method` module.
    pub constant: &'static str,
    /// The method name on the wire.
    pub method: &'static str,
    /// Who sends it.
    pub direction: Direction,
    /// The manifest type of its params, or `None` when the hub keeps them
    /// raw (or the method has none).
    pub params: Option<&'static str>,
    /// The manifest type of its result, or `None` when the hub sends or
    /// reads none.
    pub result: Option<&'static str>,
}

/// The methods the hub speaks, in the order the `method` module lists them.
pub const METHODS: &[Method] = &[
    Method {
        constant: "INITIALIZE",
        method: "initialize",
        direction: Direction::ClientRequest,
        params: Some("InitializeParams"),
        result: Some("InitializeResponse"),
    },
    Method {
        constant: "INITIALIZED",
        method: "initialized",
        direction: Direction::ClientNotification,
        params: None,
        result: None,
    },
    Method {
        constant: "ACCOUNT_READ",
        method: "account/read",
        direction: Direction::ClientRequest,
        params: Some("GetAccountParams"),
        result: Some("GetAccountResponse"),
    },
    Method {
        constant: "MODEL_LIST",
        method: "model/list",
        direction: Direction::ClientRequest,
        params: Some("ModelListParams"),
        result: Some("ModelListResponse"),
    },
    Method {
        constant: "THREAD_START",
        method: "thread/start",
        direction: Direction::ClientRequest,
        params: Some("ThreadStartParams"),
        result: Some("ThreadStartResponse"),
    },
    Method {
        constant: "TURN_START",
        method: "turn/start",
        direction: Direction::ClientRequest,
        params: Some("TurnStartParams"),
        result: Some("TurnStartResponse"),
    },
    Method {
        constant: "TURN_STEER",
        method: "turn/steer",
        direction: Direction::ClientRequest,
        params: Some("TurnSteerParams"),
        result: Some("TurnSteerResponse"),
    },
    Method {
        constant: "TURN_INTERRUPT",
        method: "turn/interrupt",
        direction: Direction::ClientRequest,
        params: Some("TurnInterruptParams"),
        result: Some("TurnInterruptResponse"),
    },
    Method {
        constant: "TURN_COMPLETED",
        method: "turn/completed",
        direction: Direction::ServerNotification,
        params: Some("TurnCompletedNotification"),
        result: None,
    },
    Method {
        constant: "ITEM_COMPLETED",
        method: "item/completed",
        direction: Direction::ServerNotification,
        params: Some("ItemCompletedNotification"),
        result: None,
    },
    Method {
        constant: "ERROR",
        method: "error",
        direction: Direction::ServerNotification,
        params: Some("ErrorNotification"),
        result: None,
    },
    Method {
        constant: "THREAD_TOKEN_USAGE_UPDATED",
        method: "thread/tokenUsage/updated",
        direction: Direction::ServerNotification,
        params: Some("ThreadTokenUsageUpdatedNotification"),
        result: None,
    },
    Method {
        constant: "ACCOUNT_RATE_LIMITS_UPDATED",
        method: "account/rateLimits/updated",
        direction: Direction::ServerNotification,
        params: Some("AccountRateLimitsUpdatedNotification"),
        result: None,
    },
    Method {
        constant: "COMMAND_EXECUTION_REQUEST_APPROVAL",
        method: "item/commandExecution/requestApproval",
        direction: Direction::ServerRequest,
        params: Some("CommandExecutionRequestApprovalParams"),
        result: Some("CommandExecutionRequestApprovalResponse"),
    },
    Method {
        constant: "FILE_CHANGE_REQUEST_APPROVAL",
        method: "item/fileChange/requestApproval",
        direction: Direction::ServerRequest,
        params: Some("FileChangeRequestApprovalParams"),
        result: Some("FileChangeRequestApprovalResponse"),
    },
    Method {
        constant: "PERMISSIONS_REQUEST_APPROVAL",
        method: "item/permissions/requestApproval",
        direction: Direction::ServerRequest,
        params: Some("PermissionsRequestApprovalParams"),
        result: Some("PermissionsRequestApprovalResponse"),
    },
    // The hub answers the next three without reading their params: a tool
    // call and a user-input request get an error, an elicitation a decline.
    Method {
        constant: "TOOL_CALL",
        method: "item/tool/call",
        direction: Direction::ServerRequest,
        params: None,
        result: None,
    },
    Method {
        constant: "TOOL_REQUEST_USER_INPUT",
        method: "item/tool/requestUserInput",
        direction: Direction::ServerRequest,
        params: None,
        result: None,
    },
    Method {
        constant: "MCP_SERVER_ELICITATION_REQUEST",
        method: "mcpServer/elicitation/request",
        direction: Direction::ServerRequest,
        params: None,
        result: Some("McpServerElicitationRequestResponse"),
    },
];

/// One type the hub reads.
#[derive(Debug)]
pub struct Read {
    /// The schema file it is taken from, relative to the schema folder.
    pub file: &'static str,
    /// The type's name: the file's root title, a definition name, or the
    /// title of one variant of a union.
    pub name: &'static str,
    /// For an object, the schema names of the fields that get Rust types;
    /// for a union tagged by `type`, the titles of the variants that do.
    /// Empty for every other shape, which is generated whole.
    pub read: &'static [&'static str],
}

const JSONRPC: &str = "JSONRPCMessage.json";
const SERVER_NOTIFICATION: &str = "ServerNotification.json";
const INITIALIZE_PARAMS: &str = "v1/InitializeParams.json";
const INITIALIZE_RESPONSE: &str = "v1/InitializeResponse.json";
const GET_ACCOUNT_PARAMS: &str = "v2/GetAccountParams.json";
const GET_ACCOUNT_RESPONSE: &str = "v2/GetAccountResponse.json";
const MODEL_LIST_PARAMS: &str = "v2/ModelListParams.json";
const MODEL_LIST_RESPONSE: &str = "v2/ModelListResponse.json";
const THREAD_START_PARAMS: &str = "v2/ThreadStartParams.json";
const THREAD_START_RESPONSE: &str = "v2/ThreadStartResponse.json";
const TURN_START_PARAMS: &str = "v2/TurnStartParams.json";
const TURN_START_RESPONSE: &str = "v2/TurnStartResponse.json";
const TURN_STEER_PARAMS: &str = "v2/TurnSteerParams.json";
const TURN_STEER_RESPONSE: &str = "v2/TurnSteerResponse.json";
const TURN_INTERRUPT_PARAMS: &str = "v2/TurnInterruptParams.json";
const TURN_INTERRUPT_RESPONSE: &str = "v2/TurnInterruptResponse.json";
const TURN_COMPLETED: &str = "v2/TurnCompletedNotification.json";
const ITEM_COMPLETED: &str = "v2/ItemCompletedNotification.json";
const ERROR_NOTIFICATION: &str = "v2/ErrorNotification.json";
const TOKEN_USAGE_UPDATED: &str = "v2/ThreadTokenUsageUpdatedNotification.json";
const RATE_LIMITS_UPDATED: &str = "v2/AccountRateLimitsUpdatedNotification.json";
const COMMAND_APPROVAL_PARAMS: &str = "CommandExecutionRequestApprovalParams.json";
const COMMAND_APPROVAL_RESPONSE: &str = "CommandExecutionRequestApprovalResponse.json";
const FILE_APPROVAL_PARAMS: &str = "FileChangeRequestApprovalParams.json";
const FILE_APPROVAL_RESPONSE: &str = "FileChangeRequestApprovalResponse.json";
const PERMISSIONS_PARAMS: &str = "PermissionsRequestApprovalParams.json";
const PERMISSIONS_RESPONSE: &str = "PermissionsRequestApprovalResponse.json";
const ELICITATION_RESPONSE: &str = "McpServerElicitationRequestResponse.json";

/// The manifest: every type the hub reads, in the order the generated file
/// lists them.
pub const TYPES: &[Read] = &[
    // The JSON-RPC envelope of every line.
    Read {
        file: JSONRPC,
        name: "JSONRPCRequest",
        read: &["id", "method", "params"],
    },
    Read {
        file: JSONRPC,
        name: "JSONRPCNotification",
        read: &["method", "params"],
    },
    Read {
        file: JSONRPC,
        name: "JSONRPCResponse",
        read: &["id", "result"],
    },
    Read {
        file: JSONRPC,
        name: "JSONRPCError",
        read: &["id", "error"],
    },
    Read {
        file: JSONRPC,
        name: "JSONRPCErrorError",
        read: &["code", "message", "data"],
    },
    Read {
        file: JSONRPC,
        name: "RequestId",
        read: &[],
    },
    Read {
        file: SERVER_NOTIFICATION,
        name: "ServerNotification",
        read: &["method", "params", "emittedAtMs"],
    },
    // initialize
    Read {
        file: INITIALIZE_PARAMS,
        name: "InitializeParams",
        read: &["clientInfo", "capabilities"],
    },
    Read {
        file: INITIALIZE_PARAMS,
        name: "ClientInfo",
        read: &["name", "title", "version"],
    },
    Read {
        file: INITIALIZE_PARAMS,
        name: "InitializeCapabilities",
        read: &["experimentalApi", "optOutNotificationMethods"],
    },
    Read {
        file: INITIALIZE_RESPONSE,
        name: "InitializeResponse",
        read: &["userAgent"],
    },
    // account/read: the account's `type` is the worker's auth source.
    Read {
        file: GET_ACCOUNT_PARAMS,
        name: "GetAccountParams",
        read: &["refreshToken"],
    },
    Read {
        file: GET_ACCOUNT_RESPONSE,
        name: "GetAccountResponse",
        read: &["account", "requiresOpenaiAuth"],
    },
    Read {
        file: GET_ACCOUNT_RESPONSE,
        name: "Account",
        read: &[],
    },
    // model/list: the efforts a model supports.
    Read {
        file: MODEL_LIST_PARAMS,
        name: "ModelListParams",
        read: &["cursor", "includeHidden"],
    },
    Read {
        file: MODEL_LIST_RESPONSE,
        name: "ModelListResponse",
        read: &["data", "nextCursor"],
    },
    Read {
        file: MODEL_LIST_RESPONSE,
        name: "Model",
        read: &[
            "id",
            "model",
            "isDefault",
            "hidden",
            "defaultReasoningEffort",
            "supportedReasoningEfforts",
        ],
    },
    Read {
        file: MODEL_LIST_RESPONSE,
        name: "ReasoningEffortOption",
        read: &["reasoningEffort", "description"],
    },
    Read {
        file: MODEL_LIST_RESPONSE,
        name: "ReasoningEffort",
        read: &[],
    },
    // thread/start
    Read {
        file: THREAD_START_PARAMS,
        name: "ThreadStartParams",
        read: &[
            "model",
            "cwd",
            "developerInstructions",
            "approvalPolicy",
            "sandbox",
            "config",
            "ephemeral",
        ],
    },
    Read {
        file: THREAD_START_PARAMS,
        name: "AskForApproval",
        read: &[],
    },
    Read {
        file: THREAD_START_PARAMS,
        name: "SandboxMode",
        read: &[],
    },
    Read {
        file: THREAD_START_RESPONSE,
        name: "ThreadStartResponse",
        read: &["thread", "model", "reasoningEffort"],
    },
    Read {
        file: THREAD_START_RESPONSE,
        name: "Thread",
        read: &["id", "cliVersion", "model", "reasoningEffort"],
    },
    // turn/start
    Read {
        file: TURN_START_PARAMS,
        name: "TurnStartParams",
        read: &[
            "threadId",
            "input",
            "model",
            "effort",
            "outputSchema",
            "sandboxPolicy",
            "approvalPolicy",
            "cwd",
        ],
    },
    Read {
        file: TURN_START_PARAMS,
        name: "UserInput",
        read: &["TextUserInput"],
    },
    Read {
        file: TURN_START_PARAMS,
        name: "TextUserInput",
        read: &["text"],
    },
    Read {
        file: TURN_START_PARAMS,
        name: "SandboxPolicy",
        read: &["ExternalSandboxSandboxPolicy"],
    },
    Read {
        file: TURN_START_PARAMS,
        name: "ExternalSandboxSandboxPolicy",
        read: &["networkAccess"],
    },
    Read {
        file: TURN_START_PARAMS,
        name: "NetworkAccess",
        read: &[],
    },
    Read {
        file: TURN_START_RESPONSE,
        name: "TurnStartResponse",
        read: &["turn"],
    },
    Read {
        file: TURN_START_RESPONSE,
        name: "Turn",
        read: &["id", "status", "error"],
    },
    Read {
        file: TURN_START_RESPONSE,
        name: "TurnStatus",
        read: &[],
    },
    // `codexErrorInfo` stays raw although the hub reads it: the schema
    // leaves it open to any string or object.
    Read {
        file: TURN_START_RESPONSE,
        name: "TurnError",
        read: &["message", "additionalDetails"],
    },
    // turn/steer and turn/interrupt
    Read {
        file: TURN_STEER_PARAMS,
        name: "TurnSteerParams",
        read: &["threadId", "expectedTurnId", "input"],
    },
    Read {
        file: TURN_STEER_RESPONSE,
        name: "TurnSteerResponse",
        read: &["turnId"],
    },
    Read {
        file: TURN_INTERRUPT_PARAMS,
        name: "TurnInterruptParams",
        read: &["threadId", "turnId"],
    },
    Read {
        file: TURN_INTERRUPT_RESPONSE,
        name: "TurnInterruptResponse",
        read: &[],
    },
    // Notifications.
    Read {
        file: TURN_COMPLETED,
        name: "TurnCompletedNotification",
        read: &["threadId", "turn"],
    },
    Read {
        file: ITEM_COMPLETED,
        name: "ItemCompletedNotification",
        read: &["threadId", "turnId", "item"],
    },
    Read {
        file: ITEM_COMPLETED,
        name: "ThreadItem",
        read: &["AgentMessageThreadItem"],
    },
    Read {
        file: ITEM_COMPLETED,
        name: "AgentMessageThreadItem",
        read: &["id", "text", "phase"],
    },
    Read {
        file: ITEM_COMPLETED,
        name: "MessagePhase",
        read: &[],
    },
    Read {
        file: ERROR_NOTIFICATION,
        name: "ErrorNotification",
        read: &["threadId", "turnId", "error", "willRetry"],
    },
    Read {
        file: TOKEN_USAGE_UPDATED,
        name: "ThreadTokenUsageUpdatedNotification",
        read: &["threadId", "turnId", "tokenUsage"],
    },
    Read {
        file: TOKEN_USAGE_UPDATED,
        name: "ThreadTokenUsage",
        read: &["total", "last", "modelContextWindow"],
    },
    Read {
        file: TOKEN_USAGE_UPDATED,
        name: "TokenUsageBreakdown",
        read: &[
            "inputTokens",
            "cachedInputTokens",
            "cacheWriteInputTokens",
            "outputTokens",
            "reasoningOutputTokens",
            "totalTokens",
        ],
    },
    Read {
        file: RATE_LIMITS_UPDATED,
        name: "AccountRateLimitsUpdatedNotification",
        read: &["rateLimits"],
    },
    Read {
        file: RATE_LIMITS_UPDATED,
        name: "RateLimitSnapshot",
        read: &["limitId", "primary", "secondary", "rateLimitReachedType"],
    },
    Read {
        file: RATE_LIMITS_UPDATED,
        name: "RateLimitWindow",
        read: &["usedPercent", "windowDurationMins", "resetsAt"],
    },
    Read {
        file: RATE_LIMITS_UPDATED,
        name: "RateLimitReachedType",
        read: &[],
    },
    // Server requests and the hub's answers.
    Read {
        file: COMMAND_APPROVAL_PARAMS,
        name: "CommandExecutionRequestApprovalParams",
        read: &["threadId", "turnId", "itemId", "command", "cwd", "reason"],
    },
    Read {
        file: COMMAND_APPROVAL_PARAMS,
        name: "LegacyAppPathString",
        read: &[],
    },
    Read {
        file: COMMAND_APPROVAL_RESPONSE,
        name: "CommandExecutionRequestApprovalResponse",
        read: &["decision"],
    },
    Read {
        file: COMMAND_APPROVAL_RESPONSE,
        name: "CommandExecutionApprovalDecision",
        read: &[],
    },
    Read {
        file: FILE_APPROVAL_PARAMS,
        name: "FileChangeRequestApprovalParams",
        read: &["threadId", "turnId", "itemId", "grantRoot", "reason"],
    },
    Read {
        file: FILE_APPROVAL_RESPONSE,
        name: "FileChangeRequestApprovalResponse",
        read: &["decision"],
    },
    Read {
        file: FILE_APPROVAL_RESPONSE,
        name: "FileChangeApprovalDecision",
        read: &[],
    },
    Read {
        file: PERMISSIONS_PARAMS,
        name: "PermissionsRequestApprovalParams",
        read: &[
            "threadId",
            "turnId",
            "itemId",
            "cwd",
            "reason",
            "permissions",
        ],
    },
    Read {
        file: PERMISSIONS_PARAMS,
        name: "RequestPermissionProfile",
        read: &["fileSystem", "network"],
    },
    Read {
        file: PERMISSIONS_PARAMS,
        name: "AdditionalFileSystemPermissions",
        read: &["read", "write"],
    },
    Read {
        file: PERMISSIONS_PARAMS,
        name: "AdditionalNetworkPermissions",
        read: &["enabled"],
    },
    Read {
        file: PERMISSIONS_RESPONSE,
        name: "PermissionsRequestApprovalResponse",
        read: &["permissions", "scope"],
    },
    Read {
        file: PERMISSIONS_RESPONSE,
        name: "GrantedPermissionProfile",
        read: &["fileSystem", "network"],
    },
    Read {
        file: PERMISSIONS_RESPONSE,
        name: "PermissionGrantScope",
        read: &[],
    },
    Read {
        file: ELICITATION_RESPONSE,
        name: "McpServerElicitationRequestResponse",
        read: &["action"],
    },
    Read {
        file: ELICITATION_RESPONSE,
        name: "McpServerElicitationAction",
        read: &[],
    },
];

/// The variants of `ServerMessage`, a line Codex writes, each with the
/// manifest type it is read as. The schema's generic envelope declares no
/// `emittedAtMs`, which every server notification carries, so a
/// notification is read as `ServerNotification`.
pub const SERVER_MESSAGE: &[(&str, &str)] = &[
    ("Request", "JSONRPCRequest"),
    ("Notification", "ServerNotification"),
    ("Response", "JSONRPCResponse"),
    ("Error", "JSONRPCError"),
];

/// Why the types could not be generated.
#[derive(Debug)]
pub enum Error {
    /// A schema file could not be read.
    Read { path: PathBuf, source: io::Error },
    /// A schema file is not JSON.
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    /// The generated file could not be written.
    Write { path: PathBuf, source: io::Error },
    /// A manifest type is not in its schema file.
    Missing { file: String, name: String },
    /// A manifest entry names a field or variant its schema type lacks.
    UnknownField { name: String, field: String },
    /// A field the hub reads, or a method, refers to a type the manifest
    /// does not list.
    Unlisted { name: String, target: String },
    /// A schema file defines a manifest type differently from the file the
    /// manifest takes it from.
    Conflict { name: String, file: String },
    /// A type or a read field has a schema shape the generator does not
    /// translate.
    Unsupported { name: String, reason: String },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read { path, source } => write!(f, "cannot read {}: {source}", path.display()),
            Self::Parse { path, source } => write!(f, "{} is not JSON: {source}", path.display()),
            Self::Write { path, source } => {
                write!(f, "cannot write {}: {source}", path.display())
            }
            Self::Missing { file, name } => write!(f, "{file} defines no type {name}"),
            Self::UnknownField { name, field } => {
                write!(f, "type {name} has no field or variant {field}")
            }
            Self::Unlisted { name, target } => {
                write!(
                    f,
                    "{name} refers to {target}, which the manifest does not list"
                )
            }
            Self::Conflict { name, file } => {
                write!(
                    f,
                    "{file} defines {name} differently from the manifest's file"
                )
            }
            Self::Unsupported { name, reason } => write!(f, "{name}: {reason}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read { source, .. } | Self::Write { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source),
            Self::Missing { .. }
            | Self::UnknownField { .. }
            | Self::Unlisted { .. }
            | Self::Conflict { .. }
            | Self::Unsupported { .. } => None,
        }
    }
}

/// Generates the text of [`TYPES_FILE`] from the schema files under
/// `schema_dir`.
///
/// # Errors
///
/// [`Error::Read`] or [`Error::Parse`] for a schema file of the manifest
/// that is absent or not JSON, and the manifest errors
/// ([`Error::Missing`], [`Error::UnknownField`], [`Error::Unlisted`],
/// [`Error::Conflict`], [`Error::Unsupported`]) when the schema no longer
/// fits [`TYPES`], [`METHODS`] or [`SERVER_MESSAGE`].
pub fn generate(schema_dir: &Path) -> Result<String, Error> {
    let mut docs = BTreeMap::new();
    for file in schema_files() {
        let path = schema_dir.join(file);
        let text = fs::read_to_string(&path).map_err(|source| Error::Read {
            path: path.clone(),
            source,
        })?;
        let doc: Value =
            serde_json::from_str(&text).map_err(|source| Error::Parse { path, source })?;
        docs.insert(file, doc);
    }
    let mut located = BTreeMap::new();
    for read in TYPES {
        let found = locate(&docs[read.file], read.name).ok_or_else(|| Error::Missing {
            file: read.file.to_owned(),
            name: read.name.to_owned(),
        })?;
        located.insert(read.name, found);
    }
    let generator = Generator {
        docs: &docs,
        located,
    };
    let mut out = HEADER.replace("{version}", CODEX_VERSION);
    generator.methods(&mut out)?;
    generator.server_message(&mut out)?;
    for read in TYPES {
        out.push('\n');
        generator.item(read, &mut out)?;
    }
    Ok(out)
}

const HEADER: &str = "\
//! The app-server types the hub reads, generated from the pinned Codex
//! schema.
//!
//! `cargo xtask codex-types` writes this file from the codex {version} schema
//! under `crates/eawf-hub/data/codex/{version}/`; change the manifest in
//! `crates/xtask/src/codex_types.rs`, not this file. A field the hub reads
//! has a Rust type, every other field the schema declares is kept as a raw
//! JSON value, and a field the schema does not declare is refused.

use serde::{Deserialize, Serialize};
";

/// Where a manifest type's schema sits in its file.
struct Located<'a> {
    node: &'a Value,
    /// Whether the type is one variant of a union tagged by `type`.
    variant: bool,
    /// The properties every variant of the enclosing union shares.
    shared: Option<&'a Map<String, Value>>,
}

/// Finds `name` in `doc`: the root by its title, then the definitions, then
/// the variants of each union by their titles.
fn locate<'a>(doc: &'a Value, name: &str) -> Option<Located<'a>> {
    if doc.get("title").and_then(Value::as_str) == Some(name) {
        return Some(Located {
            node: doc,
            variant: false,
            shared: None,
        });
    }
    let definitions = doc.get("definitions").and_then(Value::as_object);
    if let Some(node) = definitions.and_then(|definitions| definitions.get(name)) {
        return Some(Located {
            node,
            variant: false,
            shared: None,
        });
    }
    let mut unions: Vec<&Value> = definitions
        .map(|definitions| sorted(definitions).into_iter().map(|(_, v)| v).collect())
        .unwrap_or_default();
    unions.push(doc);
    for union in unions {
        let Some(variants) = union.get("oneOf").and_then(Value::as_array) else {
            continue;
        };
        for variant in variants {
            if variant.get("title").and_then(Value::as_str) == Some(name) {
                return Some(Located {
                    node: variant,
                    variant: true,
                    shared: union.get("properties").and_then(Value::as_object),
                });
            }
        }
    }
    None
}

/// The entries of `map` sorted by key, whatever order serde_json keeps.
fn sorted(map: &Map<String, Value>) -> Vec<(&str, &Value)> {
    let mut entries: Vec<(&str, &Value)> = map.iter().map(|(k, v)| (k.as_str(), v)).collect();
    entries.sort_by_key(|(k, _)| *k);
    entries
}

/// One alternative of a union tagged externally, as serde spells it: a bare
/// string, or an object with one key.
enum External<'a> {
    Unit {
        value: &'a str,
        doc: Option<&'a str>,
    },
    Object {
        key: &'a str,
        doc: Option<&'a str>,
    },
}

/// One alternative of an untagged union of primitives.
struct Untagged {
    label: &'static str,
    rust: String,
}

/// The schema shapes the generator translates.
enum Shape<'a> {
    Struct,
    Envelope(BTreeMap<String, Value>, BTreeSet<String>),
    External(Vec<External<'a>>),
    Internal(Vec<(&'a str, &'a Value)>),
    Untagged(Vec<Untagged>),
    Alias(String),
}

/// The Rust type of one schema node, and whether the node admits `null`.
struct FieldType {
    rust: String,
    nullable: bool,
    /// Whether the type implements `Default`; a manifest type does not.
    default: bool,
}

struct Generator<'a> {
    docs: &'a BTreeMap<&'static str, Value>,
    located: BTreeMap<&'static str, Located<'a>>,
}

impl<'a> Generator<'a> {
    fn methods(&self, out: &mut String) -> Result<(), Error> {
        out.push_str(
            "\n/// The method names of the requests and notifications the hub speaks.\npub mod method {\n",
        );
        for (index, method) in METHODS.iter().enumerate() {
            for target in method.params.iter().chain(method.result.iter()) {
                if !self.located.contains_key(target) {
                    return Err(Error::Unlisted {
                        name: method.method.to_owned(),
                        target: (*target).to_owned(),
                    });
                }
            }
            if index > 0 {
                out.push('\n');
            }
            let params = match method.params {
                Some(name) => format!("params [`{name}`](super::{name})"),
                None => "params kept raw".to_owned(),
            };
            let result = match method.result {
                Some(name) => format!(", result [`{name}`](super::{name})"),
                None => String::new(),
            };
            out.push_str(&format!(
                "    /// `{}`, {}: {params}{result}.\n",
                method.method,
                method.direction.phrase()
            ));
            let line = format!(
                "    pub const {}: &str = \"{}\";",
                method.constant, method.method
            );
            if line.len() > MAX_WIDTH {
                out.push_str(&format!(
                    "    pub const {}: &str =\n        \"{}\";\n",
                    method.constant, method.method
                ));
            } else {
                out.push_str(&line);
                out.push('\n');
            }
        }
        out.push_str("}\n");
        Ok(())
    }

    fn item(&self, read: &Read, out: &mut String) -> Result<(), Error> {
        let located = &self.located[read.name];
        let node = located.node;
        doc_lines(out, "", node.get("description").and_then(Value::as_str)).unwrap_or_else(|| {
            out.push_str(&format!("/// `{}` in the app-server schema.\n", read.name))
        });
        match shape(read.name, node)? {
            Shape::Struct => {
                let mut properties: BTreeMap<&str, &Value> = BTreeMap::new();
                if let Some(shared) = located.shared {
                    properties.extend(sorted(shared));
                }
                if let Some(own) = node.get("properties").and_then(Value::as_object) {
                    properties.extend(sorted(own));
                }
                if located.variant {
                    properties.remove("type");
                }
                let required: BTreeSet<&str> = node
                    .get("required")
                    .and_then(Value::as_array)
                    .map(|names| names.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                self.structure(read, &properties, &required, out)
            }
            Shape::Envelope(properties, required) => {
                let properties = properties.iter().map(|(k, v)| (k.as_str(), v)).collect();
                let required = required.iter().map(String::as_str).collect();
                self.structure(read, &properties, &required, out)
            }
            Shape::External(alternatives) => {
                if !read.read.is_empty() {
                    return Err(not_selectable(read));
                }
                external(read.name, &alternatives, out);
                Ok(())
            }
            Shape::Internal(variants) => self.internal(read, &variants, out),
            Shape::Untagged(alternatives) => {
                if !read.read.is_empty() {
                    return Err(not_selectable(read));
                }
                untagged(read.name, &alternatives, out);
                Ok(())
            }
            Shape::Alias(rust) => {
                if !read.read.is_empty() {
                    return Err(not_selectable(read));
                }
                out.push_str(&format!("pub type {} = {rust};\n", read.name));
                Ok(())
            }
        }
    }

    fn structure(
        &self,
        read: &Read,
        properties: &BTreeMap<&str, &Value>,
        required: &BTreeSet<&str>,
        out: &mut String,
    ) -> Result<(), Error> {
        for field in read.read {
            if !properties.contains_key(field) {
                return Err(Error::UnknownField {
                    name: read.name.to_owned(),
                    field: (*field).to_owned(),
                });
            }
        }
        let mut fields = String::new();
        let mut default = true;
        for (index, (name, schema)) in properties.iter().enumerate() {
            let required = required.contains(name);
            let (rust, skip) = if read.read.contains(name) {
                let field = self.field_type(read, name, schema)?;
                default &= field.default || !required || field.nullable;
                if required && !field.nullable {
                    (field.rust, false)
                } else {
                    (format!("Option<{}>", field.rust), !required)
                }
            } else if required {
                ("serde_json::Value".to_owned(), false)
            } else {
                ("Option<serde_json::Value>".to_owned(), true)
            };
            let doc = schema.get("description").and_then(Value::as_str);
            if index > 0 && doc.is_some() {
                fields.push('\n');
            }
            doc_lines(&mut fields, "    ", doc);
            let ident = field_ident(name);
            if ident.trim_start_matches("r#") != *name {
                fields.push_str(&format!("    #[serde(rename = \"{name}\")]\n"));
            }
            if skip {
                fields.push_str("    #[serde(skip_serializing_if = \"Option::is_none\")]\n");
            }
            fields.push_str(&format!("    pub {ident}: {rust},\n"));
        }
        let derive_default = if default { "Default, " } else { "" };
        out.push_str(&format!(
            "#[derive(Debug, Clone, {derive_default}PartialEq, Serialize, Deserialize)]\n"
        ));
        out.push_str("#[serde(deny_unknown_fields)]\n");
        if fields.is_empty() {
            out.push_str(&format!("pub struct {} {{}}\n", read.name));
        } else {
            out.push_str(&format!("pub struct {} {{\n{fields}}}\n", read.name));
        }
        Ok(())
    }

    fn internal(
        &self,
        read: &Read,
        variants: &[(&str, &Value)],
        out: &mut String,
    ) -> Result<(), Error> {
        let titles: BTreeSet<&str> = variants
            .iter()
            .filter_map(|(_, variant)| variant.get("title").and_then(Value::as_str))
            .collect();
        for selected in read.read {
            if !titles.contains(selected) {
                return Err(Error::UnknownField {
                    name: read.name.to_owned(),
                    field: (*selected).to_owned(),
                });
            }
            if !self.located.contains_key(selected) {
                return Err(Error::Unlisted {
                    name: read.name.to_owned(),
                    target: (*selected).to_owned(),
                });
            }
        }
        out.push_str("#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]\n");
        out.push_str("#[serde(tag = \"type\")]\n");
        out.push_str(&format!("pub enum {} {{\n", read.name));
        for (index, (tag, variant)) in variants.iter().enumerate() {
            let doc = variant.get("description").and_then(Value::as_str);
            if index > 0 && doc.is_some() {
                out.push('\n');
            }
            doc_lines(out, "    ", doc);
            let title = variant.get("title").and_then(Value::as_str);
            let content = match title {
                Some(title) if read.read.contains(&title) => format!("Box<{title}>"),
                Some(_) | None => "serde_json::Map<String, serde_json::Value>".to_owned(),
            };
            push_variant(out, tag, &format!("({content})"));
        }
        out.push_str("}\n");
        Ok(())
    }

    fn server_message(&self, out: &mut String) -> Result<(), Error> {
        out.push_str(
            "\n/// A line Codex writes: a request, a notification, or the answer to a\n/// request the hub sent.\n",
        );
        out.push_str("#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]\n");
        out.push_str("#[serde(untagged)]\npub enum ServerMessage {\n");
        for (variant, target) in SERVER_MESSAGE {
            if !self.located.contains_key(target) {
                return Err(Error::Unlisted {
                    name: "ServerMessage".to_owned(),
                    target: (*target).to_owned(),
                });
            }
            out.push_str(&format!("    {variant}({target}),\n"));
        }
        out.push_str("}\n");
        Ok(())
    }

    /// Checks that `target`, referred to from `file`, is a manifest type
    /// that `file` defines as the manifest's own file does.
    fn check_ref(&self, read: &Read, file: &str, target: &str) -> Result<(), Error> {
        let Some(listed) = self.located.get(target) else {
            return Err(Error::Unlisted {
                name: read.name.to_owned(),
                target: target.to_owned(),
            });
        };
        let here = self.docs[file]
            .get("definitions")
            .and_then(|definitions| definitions.get(target));
        if here != Some(listed.node) {
            return Err(Error::Conflict {
                name: target.to_owned(),
                file: file.to_owned(),
            });
        }
        Ok(())
    }

    fn field_type(&self, read: &Read, field: &str, schema: &Value) -> Result<FieldType, Error> {
        let unsupported = |reason: &str| Error::Unsupported {
            name: format!("{}.{field}", read.name),
            reason: reason.to_owned(),
        };
        let any = FieldType {
            rust: "serde_json::Value".to_owned(),
            nullable: false,
            default: true,
        };
        let object = match schema {
            Value::Bool(true) => return Ok(any),
            Value::Object(object) => object,
            Value::Null
            | Value::Bool(false)
            | Value::Number(_)
            | Value::String(_)
            | Value::Array(_) => {
                return Err(unsupported("the schema is not an object"));
            }
        };
        if let Some(target) = reference(schema) {
            self.check_ref(read, read.file, target)?;
            return Ok(FieldType {
                rust: target.to_owned(),
                nullable: false,
                default: false,
            });
        }
        if let Some(options) = object.get("anyOf").and_then(Value::as_array) {
            let null = Value::Object(Map::from_iter([("type".to_owned(), Value::from("null"))]));
            let others: Vec<&Value> = options.iter().filter(|option| **option != null).collect();
            return match others.as_slice() {
                [only] if options.len() == 2 => {
                    let inner = self.field_type(read, field, only)?;
                    Ok(FieldType {
                        nullable: true,
                        ..inner
                    })
                }
                _ => Err(unsupported("an anyOf other than one type or null")),
            };
        }
        let structural = [
            "type",
            "$ref",
            "allOf",
            "oneOf",
            "enum",
            "items",
            "properties",
        ];
        if !structural.iter().any(|key| object.contains_key(*key)) {
            return Ok(any);
        }
        let (kind, nullable) = match object.get("type") {
            Some(Value::String(kind)) => (kind.as_str(), false),
            Some(Value::Array(kinds)) => match kinds.as_slice() {
                [Value::String(kind), Value::String(null)] if null == "null" => {
                    (kind.as_str(), true)
                }
                _ => return Err(unsupported("a type list other than one type and null")),
            },
            _ => return Err(unsupported("no type")),
        };
        if object.contains_key("enum") || object.contains_key("oneOf") {
            return Err(unsupported("an inline enum; move it to a definition"));
        }
        let rust = match kind {
            "string" | "boolean" | "integer" | "number" => primitive(kind, object.get("format"))
                .ok_or_else(|| unsupported("an unknown integer format"))?,
            "array" => {
                let items = object
                    .get("items")
                    .ok_or_else(|| unsupported("an array without items"))?;
                let item = self.field_type(read, field, items)?;
                if item.nullable {
                    format!("Vec<Option<{}>>", item.rust)
                } else {
                    format!("Vec<{}>", item.rust)
                }
            }
            "object"
                if object.get("additionalProperties") == Some(&Value::Bool(true))
                    && !object.contains_key("properties") =>
            {
                "serde_json::Map<String, serde_json::Value>".to_owned()
            }
            _ => return Err(unsupported("an inline object or an unknown type")),
        };
        Ok(FieldType {
            rust,
            nullable,
            default: true,
        })
    }
}

fn not_selectable(read: &Read) -> Error {
    Error::Unsupported {
        name: read.name.to_owned(),
        reason: "only an object or a union tagged by `type` takes a read list".to_owned(),
    }
}

/// Classifies a manifest type's schema node.
fn shape<'a>(name: &str, node: &'a Value) -> Result<Shape<'a>, Error> {
    let unsupported = |reason: &str| Error::Unsupported {
        name: name.to_owned(),
        reason: reason.to_owned(),
    };
    if let Some(values) = node.get("enum").and_then(Value::as_array) {
        let alternatives = string_values(values)
            .ok_or_else(|| unsupported("an enum with a value that is not a string"))?
            .into_iter()
            .map(|value| External::Unit { value, doc: None })
            .collect();
        return Ok(Shape::External(alternatives));
    }
    if let Some((properties, required)) = envelope(node) {
        return Ok(Shape::Envelope(properties, required));
    }
    if let Some(variants) = node.get("oneOf").and_then(Value::as_array) {
        if let Some(tagged) = variants.iter().map(type_tag).collect::<Option<Vec<_>>>() {
            return Ok(Shape::Internal(tagged));
        }
        let mut alternatives = Vec::new();
        for variant in variants {
            let doc = variant.get("description").and_then(Value::as_str);
            if let Some(values) = variant.get("enum").and_then(Value::as_array) {
                let values = string_values(values)
                    .ok_or_else(|| unsupported("an enum with a value that is not a string"))?;
                let doc = if values.len() == 1 { doc } else { None };
                alternatives.extend(
                    values
                        .into_iter()
                        .map(|value| External::Unit { value, doc }),
                );
            } else if let Some(key) = single_key(variant) {
                alternatives.push(External::Object { key, doc });
            } else {
                return Err(unsupported(
                    "a oneOf neither tagged by `type` nor by one key",
                ));
            }
        }
        return Ok(Shape::External(alternatives));
    }
    if let Some(options) = node.get("anyOf").and_then(Value::as_array) {
        let mut alternatives = Vec::new();
        for option in options {
            let kind = option.get("type").and_then(Value::as_str);
            let rust = kind.and_then(|kind| primitive(kind, option.get("format")));
            match (kind, rust) {
                (Some("string"), Some(rust)) => alternatives.push(Untagged {
                    label: "String",
                    rust,
                }),
                (Some("integer"), Some(rust)) => alternatives.push(Untagged {
                    label: "Integer",
                    rust,
                }),
                _ => {
                    return Err(unsupported(
                        "an anyOf alternative other than a string or an integer",
                    ));
                }
            }
        }
        return Ok(Shape::Untagged(alternatives));
    }
    match node.get("type").and_then(Value::as_str) {
        Some("object") => Ok(Shape::Struct),
        Some(kind @ ("string" | "boolean" | "integer" | "number")) => {
            primitive(kind, node.get("format"))
                .map(Shape::Alias)
                .ok_or_else(|| unsupported("an unknown integer format"))
        }
        _ => Err(unsupported("no translatable shape")),
    }
}

/// The definition a `$ref`, or an `allOf` of one `$ref`, points to.
fn reference(schema: &Value) -> Option<&str> {
    let target = match schema.get("$ref") {
        Some(target) => target,
        None => match schema.get("allOf").and_then(Value::as_array)?.as_slice() {
            [only] => only.get("$ref")?,
            _ => return None,
        },
    };
    target.as_str()?.strip_prefix("#/definitions/")
}

/// The `type` tag of a union variant: its `type` property allows one string.
fn type_tag(variant: &Value) -> Option<(&str, &Value)> {
    let values = variant
        .get("properties")?
        .get("type")?
        .get("enum")?
        .as_array()?;
    match values.as_slice() {
        [Value::String(tag)] => Some((tag.as_str(), variant)),
        _ => None,
    }
}

/// The one key of a variant that is an object with exactly one required
/// property and no other.
fn single_key(variant: &Value) -> Option<&str> {
    if variant.get("additionalProperties") != Some(&Value::Bool(false)) {
        return None;
    }
    let properties = variant.get("properties")?.as_object()?;
    let required = variant.get("required")?.as_array()?;
    match (properties.len(), required.as_slice()) {
        (1, [Value::String(key)]) if properties.contains_key(key) => Some(key.as_str()),
        _ => None,
    }
}

fn string_values(values: &[Value]) -> Option<Vec<&str>> {
    values.iter().map(Value::as_str).collect()
}

/// The Rust type of a JSON primitive, with the integer width its format
/// names.
fn primitive(kind: &str, format: Option<&Value>) -> Option<String> {
    let rust = match (kind, format.and_then(Value::as_str)) {
        ("string", _) => "String",
        ("boolean", _) => "bool",
        ("number", _) => "f64",
        ("integer", None | Some("int64")) => "i64",
        ("integer", Some("int32")) => "i32",
        ("integer", Some("uint16")) => "u16",
        ("integer", Some("uint32")) => "u32",
        ("integer", Some("uint64" | "uint")) => "u64",
        _ => return None,
    };
    Some(rust.to_owned())
}

fn external(name: &str, alternatives: &[External<'_>], out: &mut String) {
    let all_unit = alternatives
        .iter()
        .all(|alternative| matches!(alternative, External::Unit { .. }));
    if all_unit {
        out.push_str("#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]\n");
    } else {
        out.push_str("#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]\n");
    }
    out.push_str(&format!("pub enum {name} {{\n"));
    for (index, alternative) in alternatives.iter().enumerate() {
        let (wire, doc, content) = match alternative {
            External::Unit { value, doc } => (*value, *doc, ""),
            External::Object { key, doc } => (*key, *doc, "(serde_json::Value)"),
        };
        if index > 0 && doc.is_some() {
            out.push('\n');
        }
        doc_lines(out, "    ", doc);
        push_variant(out, wire, content);
    }
    out.push_str("}\n");
}

fn untagged(name: &str, alternatives: &[Untagged], out: &mut String) {
    out.push_str("#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]\n");
    out.push_str("#[serde(untagged)]\n");
    out.push_str(&format!("pub enum {name} {{\n"));
    for Untagged { label, rust } in alternatives {
        out.push_str(&format!("    {label}({rust}),\n"));
    }
    out.push_str("}\n");
}

/// A union whose variants are tagged by `method` becomes one envelope
/// struct, because the hub dispatches on the method and parses the params
/// of only the methods it reads: `method` is a string, a property whose
/// schema differs between variants is any JSON, a property is required when
/// every variant requires it, and the union's shared properties are kept.
/// Returns `None` for any other node.
fn envelope(node: &Value) -> Option<(BTreeMap<String, Value>, BTreeSet<String>)> {
    let variants = node.get("oneOf")?.as_array()?;
    let mut properties: BTreeMap<String, Value> = BTreeMap::new();
    let mut required: Option<BTreeSet<String>> = None;
    for variant in variants {
        let own = variant.get("properties")?.as_object()?;
        if !matches!(
            own.get("method")?.get("enum")?.as_array()?.as_slice(),
            [Value::String(_)]
        ) {
            return None;
        }
        for (name, schema) in own {
            let schema = if name == "method" {
                serde_json::json!({"type": "string"})
            } else {
                schema.clone()
            };
            let merged = match properties.get(name) {
                Some(existing) if *existing != schema => Value::Bool(true),
                Some(_) | None => schema,
            };
            properties.insert(name.clone(), merged);
        }
        let names: BTreeSet<String> = variant
            .get("required")
            .and_then(Value::as_array)
            .map(|names| {
                names
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        required = Some(match required {
            Some(required) => required.intersection(&names).cloned().collect(),
            None => names,
        });
    }
    if let Some(shared) = node.get("properties").and_then(Value::as_object) {
        properties.extend(
            shared
                .iter()
                .map(|(name, schema)| (name.clone(), schema.clone())),
        );
    }
    Some((properties, required.unwrap_or_default()))
}

fn push_variant(out: &mut String, wire: &str, content: &str) {
    let variant = pascal_case(wire);
    out.push_str(&format!("    #[serde(rename = \"{wire}\")]\n"));
    out.push_str(&format!("    {variant}{content},\n"));
}

/// Writes `text` as `///` lines under `indent`, each line trimmed so no
/// line of the schema's prose turns into a doc test. Returns `None` and
/// writes nothing when there is no text.
fn doc_lines(out: &mut String, indent: &str, text: Option<&str>) -> Option<()> {
    let text = text?.trim();
    if text.is_empty() {
        return None;
    }
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            out.push_str(&format!("{indent}///\n"));
        } else {
            out.push_str(&format!("{indent}/// {line}\n"));
        }
    }
    Some(())
}

/// `on-request`, `openai/form` and `self_serve` become `OnRequest`,
/// `OpenaiForm` and `SelfServe`; `apiKey` becomes `ApiKey`.
fn pascal_case(wire: &str) -> String {
    let mut out = String::new();
    let mut upper = true;
    for c in wire.chars() {
        if c.is_ascii_alphanumeric() {
            if upper {
                out.push(c.to_ascii_uppercase());
            } else {
                out.push(c);
            }
            upper = false;
        } else {
            upper = true;
        }
    }
    out
}

/// The Rust field name of a schema property: `threadId` becomes
/// `thread_id`, `_meta` becomes `meta`, and a keyword is written raw.
fn field_ident(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim_start_matches('_').chars() {
        if c.is_ascii_uppercase() {
            if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    const KEYWORDS: &[&str] = &[
        "as", "async", "await", "box", "const", "dyn", "enum", "fn", "for", "if", "impl", "in",
        "let", "loop", "match", "mod", "move", "mut", "ref", "return", "static", "struct", "trait",
        "type", "use", "where", "while", "yield",
    ];
    if KEYWORDS.contains(&out.as_str()) {
        format!("r#{out}")
    } else {
        out
    }
}
