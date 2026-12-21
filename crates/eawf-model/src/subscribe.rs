//! The `projection.subscribe` wire types: the request, its answer and the
//! two notification frames the hub pushes after it, shared by the hub that
//! serves them and every client that decodes them.
//!
//! Each frame carries the committed record's `event_id`, the cursor a
//! resumed subscription passes as `since_event_id`.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The parameters of `projection.subscribe`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscribeParams {
    /// The absolute working directory of the client, which selects the
    /// repository.
    pub cwd: PathBuf,
    /// The route whose patches to receive, one of the closed route set;
    /// absent for every committed record as `event.push`.
    #[serde(default)]
    pub route: Option<String>,
    /// The entity key the route is about, such as a Task key for
    /// `task.detail`; needs `route`.
    #[serde(default)]
    pub key: Option<String>,
    /// The kinds of the records to receive; empty for every kind.
    #[serde(default)]
    pub kinds: Vec<EventKindName>,
    /// The `event_id` of the last frame the client read; the kept records
    /// after it arrive before the live ones.
    #[serde(default)]
    pub since_event_id: Option<String>,
}

/// The wire name of a record kind, such as `task.status`. The set of
/// names is the store's; the hub refuses a name it does not know.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(transparent)]
pub struct EventKindName(pub String);

/// The answer of `projection.subscribe`, written before any frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SubscribeAck {
    /// Always true: a refused subscription is answered as an error.
    pub ok: bool,
    /// How many frames of missed records follow before the live ones.
    pub backlog_count: u32,
}

/// The parameters of an `event.push` frame, sent for each selected record
/// to a subscription without a route.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventPush {
    /// The committed record.
    pub event: EventEnvelope,
}

/// One committed record as a frame carries it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EventEnvelope {
    /// The cursor of the record: its stream and `seq`, such as `state:42`.
    pub event_id: String,
    /// The record as its log line holds it.
    pub record: Value,
}

/// The parameters of a `projection.patch` frame, sent for each selected
/// record to a subscription with a route.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectionPatch {
    /// What the record changed in the route's view.
    pub patch: KeyedPatch,
    /// The cursor of the record.
    pub event_id: String,
}

/// What one committed record changes in one route's view.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct KeyedPatch {
    /// The route the patch applies to.
    pub route: String,
    /// The key of the entity the record changed, which the view replaces
    /// under; `None` for a record about no single entity.
    pub key: Option<String>,
    /// The record's kind, such as `task.status`.
    pub kind: String,
    /// The record's payload: the facts it sets.
    pub data: Value,
}
