//! JSON-RPC 2.0 frames as the hub reads and writes them: one JSON object
//! per line, and the closed set of error codes the hub answers with.

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::transport::PeerIdentity;

/// The `jsonrpc` member, which only version 2.0 satisfies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Version {
    /// JSON-RPC 2.0.
    #[serde(rename = "2.0")]
    V2,
}

/// A request id the client chose: a number or a string.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Id {
    /// A numeric id.
    Number(serde_json::Number),
    /// A string id.
    String(String),
}

/// The `params` member: by name or by position.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum Params {
    /// Parameters by name.
    Object(Map<String, Value>),
    /// Parameters by position.
    Array(Vec<Value>),
}

/// One request frame.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    /// Always 2.0.
    pub jsonrpc: Version,
    /// `None` when the member is absent, which makes the frame a
    /// notification that gets no answer; `Some(None)` for `"id": null`.
    #[serde(default, deserialize_with = "present")]
    pub id: Option<Option<Id>>,
    /// The operation name, such as `daemon.ping`.
    pub method: String,
    /// The parameters; `None` when the member is absent.
    #[serde(default)]
    pub params: Option<Params>,
}

impl Request {
    /// Returns the parameters as one JSON value: an object, an array, or
    /// `null` when the member is absent.
    #[must_use]
    pub fn params_value(self) -> Value {
        match self.params {
            Some(Params::Object(map)) => Value::Object(map),
            Some(Params::Array(items)) => Value::Array(items),
            None => Value::Null,
        }
    }
}

/// Reads a present `id` member, `null` included, as `Some`, so that only
/// an absent member leaves the field at its default `None`.
fn present<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Option<Id>>, D::Error> {
    Option::<Id>::deserialize(deserializer).map(Some)
}

/// The answer to a request that succeeded.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Success {
    /// Always 2.0.
    pub jsonrpc: Version,
    /// The request's id.
    pub id: Option<Id>,
    /// The operation's typed result.
    pub result: Value,
}

/// The answer to a request that failed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    /// Always 2.0.
    pub jsonrpc: Version,
    /// The request's id; `null` when the frame did not yield one.
    pub id: Option<Id>,
    /// What failed.
    pub error: ErrorObject,
}

impl Failure {
    /// Builds the answer carrying `error` for the request `id`.
    #[must_use]
    pub fn new(id: Option<Id>, error: &RpcError) -> Self {
        Self {
            jsonrpc: Version::V2,
            id,
            error: ErrorObject {
                code: error.code(),
                message: error.to_string(),
                data: None,
            },
        }
    }
}

/// The `error` member of a failure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ErrorObject {
    /// One of the codes of [`RpcError::code`].
    pub code: i64,
    /// The cause in one line.
    pub message: String,
    /// JSON-RPC's optional structured detail; no error this hub answers
    /// carries one, so a client reads a domain refusal from a result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

/// A transport or protocol failure, answered as a JSON-RPC error. A domain
/// refusal of a well-formed request is a result, not one of these.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum RpcError {
    /// The frame is not JSON.
    #[error("parse error: {0}")]
    Parse(String),
    /// The frame is JSON but not a JSON-RPC 2.0 request.
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    /// No operation of this name exists.
    #[error("method not found: {0}")]
    MethodNotFound(String),
    /// The parameters fail the operation's request type.
    #[error("invalid params: {0}")]
    InvalidParams(String),
    /// The parameters fail the request type of a projection or question
    /// read, which 0.7.4's projection and runtime reads refused as a
    /// validation failure.
    #[error("validation failed: {0}")]
    ValidationFailed(String),
    /// A defect in the hub.
    #[error("internal error: {0}")]
    Internal(String),
    /// The connecting process belongs to another user.
    #[error("unauthorized: peer {peer} is not the hub owner {owner}")]
    Unauthorized {
        /// Who connected.
        peer: PeerIdentity,
        /// Who runs the hub.
        owner: PeerIdentity,
    },
    /// A resumed subscription's cursor is older than the events the bus
    /// keeps, or unknown to it.
    #[error("catch-up too large: {0}")]
    CatchUpTooLarge(String),
}

impl RpcError {
    /// Returns the JSON-RPC code: -32700 parse, -32600 invalid request,
    /// -32601 method not found, -32602 invalid params, -32002 validation
    /// failed, -32603 internal, -32000 unauthorized and -32008 catch-up too
    /// large, as 0.7.4 answers. A guard refusal is a `status: refused` result, never an
    /// error.
    #[must_use]
    pub const fn code(&self) -> i64 {
        match self {
            Self::Parse(_) => -32_700,
            Self::InvalidRequest(_) => -32_600,
            Self::MethodNotFound(_) => -32_601,
            Self::InvalidParams(_) => -32_602,
            Self::ValidationFailed(_) => -32_002,
            Self::Internal(_) => -32_603,
            Self::Unauthorized { .. } => -32_000,
            Self::CatchUpTooLarge(_) => -32_008,
        }
    }
}

/// Parses one frame, without its line end, into a request.
///
/// # Errors
///
/// Returns the failure to answer: -32700 with a `null` id when the frame
/// is not JSON, and -32600 when it is JSON but not a request, carrying the
/// frame's `id` when that is a number or a string.
pub fn parse(frame: &[u8]) -> Result<Request, Failure> {
    let value: Value = serde_json::from_slice(frame)
        .map_err(|error| Failure::new(None, &RpcError::Parse(error.to_string())))?;
    let id = value.get("id").and_then(|id| Id::deserialize(id).ok());
    serde_json::from_value(value)
        .map_err(|error| Failure::new(id, &RpcError::InvalidRequest(error.to_string())))
}
