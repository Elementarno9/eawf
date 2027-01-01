//! The `projection.subscribe` stream: after its answer, the connection
//! receives one notification frame per committed record of the client's
//! repository that the subscription selects, in commit order.
//!
//! Without a route each selected record arrives as `event.push`; with a
//! route, as `projection.patch` naming the entity the record changed.
//! Each frame carries the record's `event_id`, the cursor a resumed
//! subscription passes as `since_event_id` to receive the kept records
//! after it before the live ones.
//!
//! A subscription ends with its connection, and when its repository is
//! unloaded; the client then resubscribes.

use eawf_model::error::RefusedStatus;
use eawf_model::subscribe::{
    EventEnvelope, EventKindName, EventPush, KeyedPatch, ProjectionPatch, SubscribeAck,
    SubscribeParams,
};
use eawf_store::record::{Body, EntityEdit, EntityRow, Kind, Payload, Record, StatusMove};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::mpsc;

use super::{Call, Method, Reply, result, validated};
use crate::bus::{Event, Subscription};
use crate::jsonrpc::{RpcError, Version};
use crate::registry::{Refusal, Refused};
use crate::resolve::repo_for;
use crate::routes::ROUTES;
use crate::server::PUSH;

/// The methods this module serves.
pub const METHODS: &[Method] = &[Method {
    name: "projection.subscribe",
    handler: subscribe,
}];

/// The operation name, as refusals carry it.
const OPERATION: &str = "projection.subscribe";

/// A JSON-RPC notification frame, which gets no answer.
#[derive(Debug, Serialize)]
struct Notification<P> {
    jsonrpc: Version,
    method: &'static str,
    params: P,
}

/// Which records a subscription receives and the frame each becomes.
#[derive(Debug)]
struct Selection {
    route: Option<Route>,
    key: Option<String>,
    kinds: Vec<Kind>,
}

/// A route of the closed set, with the entity collection its view shows
/// when it is the view of one entity.
#[derive(Debug, Clone, Copy)]
struct Route {
    name: &'static str,
    collection: Option<&'static str>,
}

/// The entity views among the routes, with the collection of the entity
/// each shows; every other route views many records, so any record may
/// move it.
const ENTITY_VIEWS: [(&str, &str); 5] = [
    ("batch.detail", "batch"),
    ("milestone", "milestone"),
    ("run.detail", "run"),
    ("task.detail", "task"),
    ("track", "track"),
];

impl Selection {
    /// Checks the route, key and kinds of `params`.
    fn new(params: &SubscribeParams) -> Result<Self, RpcError> {
        let route = match params.route.as_deref() {
            None => {
                if params.key.is_some() {
                    return Err(RpcError::InvalidParams(
                        "key needs a route to select within".to_owned(),
                    ));
                }
                None
            }
            Some(name) => {
                let (name, _) = ROUTES
                    .iter()
                    .find(|(route, _)| *route == name)
                    .ok_or_else(|| RpcError::InvalidParams(format!("unknown route {name}")))?;
                let collection = ENTITY_VIEWS
                    .iter()
                    .find(|(view, _)| view == name)
                    .map(|(_, collection)| *collection);
                Some(Route { name, collection })
            }
        };
        let kinds = params
            .kinds
            .iter()
            .map(|EventKindName(name)| {
                serde_json::from_value(Value::String(name.clone()))
                    .map_err(|_| RpcError::InvalidParams(format!("unknown event kind {name}")))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            route,
            key: params.key.clone(),
            kinds,
        })
    }

    /// Renders the frame `event` becomes for this subscription; `None`
    /// when the subscription does not select it.
    fn frame(&self, event: &Event) -> Option<String> {
        let kind = event.record.payload.kind();
        if !self.kinds.is_empty() && !self.kinds.contains(&kind) {
            return None;
        }
        let record = log_value(&event.record)?;
        let Some(route) = self.route else {
            return render(&Notification {
                jsonrpc: Version::V2,
                method: "event.push",
                params: EventPush {
                    event: EventEnvelope {
                        event_id: event.event_id.clone(),
                        record,
                    },
                },
            });
        };
        let subject = subject(&event.record);
        if let Some(collection) = route.collection
            && subject.is_none_or(|(of, _)| of != collection)
        {
            return None;
        }
        let key = subject.map(|(_, key)| key.to_owned());
        if self.key.is_some() && key != self.key {
            return None;
        }
        render(&Notification {
            jsonrpc: Version::V2,
            method: "projection.patch",
            params: ProjectionPatch {
                patch: KeyedPatch {
                    route: route.name.to_owned(),
                    key,
                    kind: kind.as_str().to_owned(),
                    data: record.get("data").cloned().unwrap_or(Value::Null),
                },
                event_id: event.event_id.clone(),
            },
        })
    }
}

/// Subscribes the connection the request arrived on, answers the backlog
/// size, and leaves the frames to a task that ends with the connection.
fn subscribe(call: Call) -> Reply {
    Box::pin(async move {
        let request: SubscribeParams = validated(call.params)?;
        let push = PUSH
            .try_with(mpsc::Sender::clone)
            .map_err(|_| RpcError::Internal(format!("{OPERATION} needs a connection")))?;
        let selection = Selection::new(&request)?;
        let state = match repo_for(&call.hub, &request.cwd).await {
            Ok(state) => state,
            Err(Refusal::Domain(error)) => {
                return result(&Refused {
                    status: RefusedStatus::Refused,
                    operation: OPERATION.to_owned(),
                    errors: vec![error],
                });
            }
            Err(Refusal::Internal(message)) => return Err(RpcError::Internal(message)),
        };
        let (backlog, subscription) = state
            .bus()
            .subscribe(request.since_event_id.as_deref())
            .map_err(|error| RpcError::CatchUpTooLarge(error.to_string()))?;
        let backlog: Vec<String> = backlog
            .iter()
            .filter_map(|event| selection.frame(event))
            .collect();
        // The backlog holds at most the bus's kept events.
        let backlog_count = u32::try_from(backlog.len()).unwrap_or(u32::MAX);
        let project = state.project().to_string();
        tokio::spawn(forward(project, selection, backlog, subscription, push));
        result(&SubscribeAck {
            ok: true,
            backlog_count,
        })
    })
}

/// Writes the backlog, then each live event the subscription selects,
/// until the connection closes or the bus ends the subscription. The
/// connection writes the subscribe answer before any of these frames.
async fn forward(
    project: String,
    selection: Selection,
    backlog: Vec<String>,
    mut subscription: Subscription,
    push: mpsc::Sender<String>,
) {
    for frame in backlog {
        if push.send(frame).await.is_err() {
            return;
        }
    }
    loop {
        let event = tokio::select! {
            () = push.closed() => return,
            event = subscription.next() => event,
        };
        let Some(event) = event else {
            tracing::info!(
                project,
                "subscription ended: it fell behind or its repository unloaded"
            );
            return;
        };
        if let Some(frame) = selection.frame(&event)
            && push.send(frame).await.is_err()
        {
            return;
        }
    }
}

/// Returns the collection and key of the entity `record` changes; `None`
/// for a record about no single entity.
fn subject(record: &Record) -> Option<(&str, &str)> {
    let Payload::Inline(body) = &record.payload else {
        return None;
    };
    match body {
        Body::TaskStatus(set) => Some(("task", set.task.as_str())),
        Body::CriterionEvidence(evidence) => Some(("task", evidence.task.as_str())),
        Body::RunStatus(set) => Some(("run", set.run.as_str())),
        Body::MilestoneSealed(sealed) => Some(("milestone", sealed.milestone.as_str())),
        Body::LegacyEntity(entity) => Some((entity.collection.as_str(), entity.key.as_str())),
        Body::LegacyRef(legacy) => Some((legacy.collection.as_str(), legacy.key.as_str())),
        Body::EntityCreated(created) => Some(match &created.entity {
            EntityRow::Track(row) => ("track", row.key.as_str()),
            EntityRow::Milestone(row) => ("milestone", row.key.as_str()),
            EntityRow::Batch(row) => ("batch", row.key.as_str()),
            EntityRow::Task(row) => ("task", row.key.as_str()),
            EntityRow::Run(row) => ("run", row.key.as_str()),
        }),
        Body::EntityEdited(edited) => Some(match &edited.edit {
            EntityEdit::Milestone(set) => ("milestone", set.key.as_str()),
            EntityEdit::Track(set) => ("track", set.key.as_str()),
        }),
        Body::EntityStatus(set) => Some(match &set.entity {
            StatusMove::Track(moved) => ("track", moved.key.as_str()),
            StatusMove::Milestone(moved) => ("milestone", moved.key.as_str()),
            StatusMove::Batch(moved) => ("batch", moved.key.as_str()),
        }),
        Body::PlanSubmitted(plan) => Some(("plan_revision", plan.proposal.key.as_str())),
        Body::PlanApplied(applied) => Some(("plan_revision", applied.plan.as_str())),
        Body::SegmentOpen(_)
        | Body::ImportAlias(_)
        | Body::LegacyDecision(_)
        | Body::MemoryNote(_)
        | Body::RecordAppended(_)
        | Body::EvidenceRecorded(_)
        | Body::FindingRecorded(_)
        | Body::RunOpen(_)
        | Body::RunLaunch(_)
        | Body::RunPhase(_)
        | Body::RunSession(_)
        | Body::RunCheckpoint(_)
        | Body::RunReport(_)
        | Body::BatchStep(_)
        | Body::LoginPaused(_)
        | Body::Usage(_)
        | Body::RateLimit(_)
        | Body::RunStall(_)
        | Body::BudgetCrossing(_)
        | Body::RunError(_)
        | Body::CommitIntent(_)
        | Body::CommitDone(_)
        | Body::SandboxDecision(_)
        | Body::Notice(_)
        | Body::QuestionSet(_)
        | Body::JailPcCheck(_) => None,
    }
}

/// Returns `record` as its log line holds it. A committed record always
/// encodes, as the writer encoded it to commit it; one that does not is
/// logged and skipped.
fn log_value(record: &Record) -> Option<Value> {
    let line = record
        .to_line()
        .inspect_err(|error| tracing::warn!(%error, seq = record.seq, "record not pushed"))
        .ok()?;
    serde_json::from_str(&line).ok()
}

/// Renders a frame as one line of JSON; a frame holds only JSON values,
/// so rendering does not fail.
fn render<T: Serialize>(frame: &T) -> Option<String> {
    serde_json::to_string(frame).ok()
}

#[cfg(test)]
mod tests {
    use eawf_store::record::Record;
    use serde_json::json;

    use super::{ENTITY_VIEWS, subject};
    use crate::routes::{Owner, ROUTES};

    #[test]
    fn an_applied_plan_is_about_its_plan_revision() {
        let line = json!({
            "seq": 1,
            "prev": null,
            "at": "2027-01-14T09:12:40.118Z",
            "kind": "plan.applied",
            "actor": "hub",
            "repo": "ABC",
            "data": {
                "plan": "PRV-0001",
                "milestone": {
                    "key": "MLS-0001", "track": "TRK-CORE", "title": "t",
                    "description": "", "status": "ACTIVE",
                },
                "batches": [],
                "tasks": [],
                "cancelled": [],
            },
        });
        let record = Record::parse_line(&line.to_string()).unwrap();
        assert_eq!(subject(&record), Some(("plan_revision", "PRV-0001")));
    }

    #[test]
    fn entity_views_are_entity_routes_of_the_closed_set() {
        for (view, _) in ENTITY_VIEWS {
            assert!(
                ROUTES
                    .iter()
                    .any(|(route, owner)| *route == view && *owner == Owner::Entity),
                "{view} is not an entity route"
            );
        }
    }
}
