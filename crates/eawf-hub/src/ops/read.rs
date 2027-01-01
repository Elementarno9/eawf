//! The entity reads: `entity.show`, `entity.list`, `daemon.status` and
//! `projection.read`.
//!
//! Every read resolves its repository from the client working directory
//! the request carries and answers from that repository's entity index.
//! The index is read on the blocking pool, never on a worker thread, so a
//! slow read leaves the two workers free for pings and other connections.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_config::model::DispatchDriver;
use eawf_layout::{Class, Repo, RuntimeKind};
use eawf_model::entity_read::{
    ActionDetail, BatchDetail, CriterionText, EntityDetail, EntityGroup, EntityListParams,
    EntityListResult, EntityRecord, EntityShowParams, EntityShowResult, EntitySummary,
    MilestoneDetail, PlanDetail, QuestionDetail, ReleaseDetail, RunDetail, TaskDetail, TrackDetail,
};
use eawf_model::error::{DomainError, ErrorCode, RefusedStatus};
use eawf_model::keys::ProjectCode;
use eawf_model::plan::EffortBucket;
use eawf_model::projection::{ERROR_OUTPUT_FACT, RouteProjection, RouteReadParams};
use eawf_model::protocol::{NativeStatus, PROTOCOL, StatusParams, StatusResult};
use eawf_model::seal::{Seal, UtcTimestamp};
use eawf_model::status::{Lifecycle as _, MilestoneStatus, RunStatus, TaskStatus};
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use serde::{Deserialize as _, Serialize};
use serde_json::{Value, json};

use super::{Call, Method, Reply, params, result, validated};
use crate::index::{EntityKind, Index, RunsLoaded};
use crate::jsonrpc::RpcError;
use crate::registry::{Refusal, Refused};
use crate::repo_state::{Phase, RepoState};
use crate::resolve::repo_for;
use crate::routes::{self, Owner};
use crate::scheduler::batch;
use crate::server::Hub;
use crate::worker::error_output;
use eawf_store::log::replay_runs;
use eawf_store::record::{Body, EntityRow, Payload};

/// The methods this module serves.
pub const METHODS: &[Method] = &[
    Method {
        name: "daemon.status",
        handler: status,
    },
    Method {
        name: "entity.list",
        handler: list,
    },
    Method {
        name: "entity.show",
        handler: show,
    },
    Method {
        name: "projection.read",
        handler: projection,
    },
];

/// The longest title a Task reads from its intent, in characters.
const DERIVED_TITLE_MAX: usize = 80;

/// The Task statuses a Task is no longer open in.
const CLOSED_TASK_STATUSES: [TaskStatus; 4] = [
    TaskStatus::Completed,
    TaskStatus::Cancelled,
    TaskStatus::Failed,
    TaskStatus::Dropped,
];

/// Returns the name of the collection the rows of `group` sit in, as
/// 0.7.4 spelled it and the index keeps it.
#[must_use]
pub const fn collection(group: EntityGroup) -> &'static str {
    match group {
        EntityGroup::Milestone => "milestone",
        EntityGroup::Plan => "plan_revision",
        EntityGroup::Batch => "batch",
        EntityGroup::Task => "task",
        EntityGroup::Run => "run",
        EntityGroup::Track => "track",
        EntityGroup::Decision => "decision",
        EntityGroup::Action => "pending_action",
        EntityGroup::Release => "release",
        EntityGroup::Question => "open_question",
    }
}

/// Returns `group` as a refusal names it.
const fn noun(group: EntityGroup) -> &'static str {
    match group {
        EntityGroup::Milestone => "Milestone",
        EntityGroup::Plan => "PlanRevision",
        EntityGroup::Batch => "Batch",
        EntityGroup::Task => "Task",
        EntityGroup::Run => "Run",
        EntityGroup::Track => "Track",
        EntityGroup::Decision => "Decision",
        EntityGroup::Action => "pending action",
        EntityGroup::Release => "release",
        EntityGroup::Question => "open question",
    }
}

/// Returns the URN of `key` of `group` in `project`; `None` for a group
/// the URN grammar has no kind for, or a key outside its kind's grammar.
fn urn_of(project: &ProjectCode, group: EntityGroup, key: &str) -> Option<Urn> {
    let key = match group {
        EntityGroup::Milestone => EntityKey::Milestone(key.parse().ok()?),
        EntityGroup::Plan => EntityKey::PlanRevision(key.parse().ok()?),
        EntityGroup::Batch => EntityKey::Batch(key.parse().ok()?),
        EntityGroup::Task => EntityKey::Task(key.parse().ok()?),
        EntityGroup::Run => EntityKey::Run(key.parse().ok()?),
        EntityGroup::Track => EntityKey::Track(key.parse().ok()?),
        EntityGroup::Decision => EntityKey::Decision(key.parse().ok()?),
        EntityGroup::Action | EntityGroup::Question => EntityKey::Question(key.parse().ok()?),
        EntityGroup::Release => return None,
    };
    Urn::new(UrnTarget::Entity {
        workspace: project.clone(),
        project: project.clone(),
        repository: project.clone(),
        key,
    })
    .ok()
}

/// One record of a group as the reads see it: the stored row with its
/// effective status, and the fields every read derives from it.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    /// The record's key.
    pub key: String,
    /// The stored row, its `status` replaced by the effective one.
    pub row: Value,
    /// The effective status.
    pub status: Option<String>,
    /// The title the record states.
    pub title: Option<String>,
    /// The record's address: the stored one, which an imported record
    /// keeps as minted, else built from its key.
    pub urn: Option<String>,
    /// The key of the record it is filed under.
    pub parent_key: Option<String>,
    /// The record's revision.
    pub revision: u64,
    /// The fields of the record's group.
    pub detail: EntityDetail,
}

/// Returns every record of `group` in the index of `project`, in key
/// order.
#[must_use]
pub fn records(
    index: &Index,
    project: &ProjectCode,
    group: EntityGroup,
    runs: RunsLoaded,
) -> Vec<Record> {
    let build = |key: &str, row: Value, status: Option<String>, detail: EntityDetail| {
        Record::new(project, group, key, row, status, detail)
    };
    let stored = |detail: fn(&Value) -> EntityDetail| stored_records(index, project, group, detail);
    let created = created_rows(index, project, group);
    let mut found: Vec<Record> = match group {
        EntityGroup::Task => index
            .tasks()
            .map(|(key, status)| {
                let row = index
                    .entity(collection(group), key)
                    .or_else(|| created.get(key))
                    .cloned()
                    .unwrap_or_else(|| json!({ "key": key }));
                let detail = task_detail(index, key, &row);
                build(key, row, Some(status.to_owned()), detail)
            })
            .collect(),
        EntityGroup::Milestone => index
            .entities(collection(group))
            .chain(created.iter().map(|(key, row)| (key.as_str(), row)))
            .map(|(key, row)| {
                let seal = index.seal(key);
                let status = seal
                    .and_then(display_status)
                    .map(|status| status.as_str().to_owned())
                    .or_else(|| moved_status(index, group, key))
                    .or_else(|| stored_status(row));
                let detail = milestone_detail(index, key, row, seal);
                build(key, row.clone(), status, detail)
            })
            .collect(),
        EntityGroup::Run => index
            .runs(runs)
            .map(|(key, status)| {
                build(
                    key,
                    json!({ "key": key }),
                    Some(status.as_str().to_owned()),
                    EntityDetail::Run(RunDetail {}),
                )
            })
            .collect(),
        EntityGroup::Decision => {
            let superseded: Vec<&str> = index
                .decisions()
                .flat_map(|row| row.supersedes.iter().map(|key| key.as_str()))
                .collect();
            index
                .decisions()
                .map(|decision| {
                    let key = decision.key.as_str();
                    let legacy = index.legacy_decision(key);
                    let status = legacy.map_or_else(
                        || {
                            if superseded.contains(&key) {
                                "SUPERSEDED"
                            } else {
                                "ACTIVE"
                            }
                        },
                        |legacy| legacy.status.as_str(),
                    );
                    let row = json!({ "key": key, "title": decision.title });
                    let detail = EntityDetail::Decision(decision.clone());
                    build(key, row, Some(status.to_owned()), detail)
                })
                .collect()
        }
        EntityGroup::Release => {
            let mut releases: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for seal in index.seals() {
                if let Some(version) = seal.imported.as_ref().and_then(|i| i.version.as_ref()) {
                    releases
                        .entry(version.as_str().to_owned())
                        .or_default()
                        .push(seal.milestone.as_str().to_owned());
                }
            }
            // An imported repository keeps its last 0.7.4 release as a
            // legacy record, which states no release cache.
            for (version, _) in index.entities(collection(group)) {
                releases.entry(version.to_owned()).or_default();
            }
            releases
                .into_iter()
                .map(|(version, milestones)| {
                    let mut row = json!({ "key": version, "milestones": milestones });
                    if let (Some(legacy), Value::Object(map)) =
                        (index.entity(collection(group), &version), &mut row)
                    {
                        let legacy = fields(legacy);
                        for (name, field) in
                            [("tag", "tag"), ("sha", "sha"), ("channel", "channel")]
                        {
                            if let Some(value) = text(legacy.get(field)) {
                                map.insert(name.to_owned(), Value::String(value));
                            }
                        }
                        if let Some(key) = text(legacy.get("key")) {
                            map.insert("release_record_id".to_owned(), Value::String(key));
                        }
                    }
                    let status = Some(MilestoneStatus::Released.as_str().to_owned());
                    build(
                        &version,
                        row,
                        status,
                        EntityDetail::Release(ReleaseDetail { milestones }),
                    )
                })
                .collect()
        }
        EntityGroup::Plan => {
            let mut plans = stored(|row| {
                EntityDetail::Plan(PlanDetail {
                    body: row
                        .get("body")
                        .and_then(|body| serde_json::from_value(body.clone()).ok()),
                    proposal: None,
                })
            });
            plans.extend(index.plans().map(|(proposal, status)| {
                let key = proposal.key.as_str();
                let milestone = &proposal.body.milestone;
                let row = json!({
                    "key": key,
                    "title": milestone.title,
                    "converted": {"milestone": milestone.key},
                });
                let detail = EntityDetail::Plan(PlanDetail {
                    body: None,
                    proposal: Some(Box::new(proposal.clone())),
                });
                build(key, row, Some(status.as_str().to_owned()), detail)
            }));
            plans
        }
        EntityGroup::Batch => stored(|row| {
            EntityDetail::Batch(BatchDetail {
                tasks: texts(row.get("converted").and_then(|c| c.get("tasks"))),
            })
        }),
        EntityGroup::Track => stored(|_| EntityDetail::Track(TrackDetail {})),
        EntityGroup::Action => stored(action_detail),
        EntityGroup::Question => stored(question_detail),
    };
    // The index counts every create, edit and move, so its revision is the
    // one a mutation's expected_revision is checked against.
    if let Some(kind) = kind_of(group) {
        for record in &mut found {
            if let Some(revision) = index.revision(kind, &record.key, runs) {
                record.revision = revision;
            }
        }
    }
    found.sort_by(|left, right| left.key.cmp(&right.key));
    found
}

/// Returns the index kind of `group`; `None` for a group the index keeps
/// no revision of.
const fn kind_of(group: EntityGroup) -> Option<EntityKind> {
    match group {
        EntityGroup::Track => Some(EntityKind::Track),
        EntityGroup::Milestone => Some(EntityKind::Milestone),
        EntityGroup::Batch => Some(EntityKind::Batch),
        EntityGroup::Task => Some(EntityKind::Task),
        EntityGroup::Run => Some(EntityKind::Run),
        EntityGroup::Plan => Some(EntityKind::PlanRevision),
        EntityGroup::Decision
        | EntityGroup::Action
        | EntityGroup::Release
        | EntityGroup::Question => None,
    }
}

/// Returns the status the last create or move set on `key` of `group`.
fn moved_status(index: &Index, group: EntityGroup, key: &str) -> Option<String> {
    index.moved_status(kind_of(group)?, key).map(str::to_owned)
}

/// Returns the rows of `group` created through the hub of `project`, whose
/// repository is the only one a Batch can name, by key, spelled
/// as the reads take a stored row: a Track's name as its title, and the
/// record it is filed under as a converted reference.
fn created_rows(
    index: &Index,
    project: &ProjectCode,
    group: EntityGroup,
) -> BTreeMap<String, Value> {
    index
        .created_rows()
        .filter_map(|row| {
            let (key, value) = match (group, row) {
                (EntityGroup::Track, EntityRow::Track(row)) => (
                    row.key.to_string(),
                    json!({"key": row.key, "title": row.name, "status": row.status.as_str()}),
                ),
                (EntityGroup::Milestone, EntityRow::Milestone(row)) => {
                    let imported = index.adopted_milestone(row.key.as_str());
                    (
                        row.key.to_string(),
                        json!({
                            "key": row.key,
                            "title": row.title,
                            "description": row.description,
                            "target_date": imported.and_then(|row| fields(row).get("target_date")),
                            "converted": {
                                "track": row.track,
                                "batches": imported.and_then(|row| row.get("converted")?.get("batches")),
                            },
                        }),
                    )
                }
                (EntityGroup::Batch, EntityRow::Batch(row)) => (
                    row.key.to_string(),
                    json!({
                        "key": row.key,
                        "title": row.title,
                        "status": row.status.as_str(),
                        "repository_ref": project,
                        "converted": {
                            "milestone": row.milestone,
                            "tasks": index.batch_tasks(row.key.as_str()),
                        },
                    }),
                ),
                (EntityGroup::Task, EntityRow::Task(row)) => {
                    let mut value = serde_json::to_value(row).ok()?;
                    value["converted"] = json!({"batch": row.batch});
                    (row.key.to_string(), value)
                }
                _ => return None,
            };
            Some((key, value))
        })
        .collect()
}

/// Returns every record of the action and question groups of `project`,
/// actions first, each group in key order. The run stream feeds neither,
/// so no proof of it is asked.
#[must_use]
pub fn question_records(index: &Index, project: &ProjectCode) -> Vec<Record> {
    let mut records = stored_records(index, project, EntityGroup::Action, action_detail);
    records.extend(stored_records(
        index,
        project,
        EntityGroup::Question,
        question_detail,
    ));
    records
}

/// Returns the records of `group` that its legacy rows hold, in key
/// order, each with its stored status and the fields `detail` reads.
fn stored_records(
    index: &Index,
    project: &ProjectCode,
    group: EntityGroup,
    detail: fn(&Value) -> EntityDetail,
) -> Vec<Record> {
    let created = created_rows(index, project, group);
    index
        .entities(collection(group))
        .chain(created.iter().map(|(key, row)| (key.as_str(), row)))
        .map(|(key, row)| {
            let status = moved_status(index, group, key).or_else(|| stored_status(row));
            Record::new(project, group, key, row.clone(), status, detail(row))
        })
        .collect()
}

/// Returns the fields of the pending action `row`.
fn action_detail(row: &Value) -> EntityDetail {
    EntityDetail::Action(ActionDetail {
        kind: text(row.get("kind")),
        subject: text(row.get("subject_ref")),
        assignee: text(row.get("assignee_ref")),
    })
}

/// Returns the fields of the open question `row`.
fn question_detail(row: &Value) -> EntityDetail {
    EntityDetail::Question(QuestionDetail {
        chosen_option: text(row.get("chosen_option_key")),
    })
}

/// Returns the status a seal displays, when the seal decides it: an
/// imported seal is RELEASED when its legacy release record names a
/// version and ACCEPTED otherwise, whatever tag of the new history holds
/// the commit that added it. A seal the importer did not write reads its
/// status from git, which no read of this module does; `None` then.
#[must_use]
pub fn display_status(seal: &Seal) -> Option<MilestoneStatus> {
    seal.imported.as_ref().map(|imported| {
        if imported.version.is_some() {
            MilestoneStatus::Released
        } else {
            MilestoneStatus::Accepted
        }
    })
}

/// Returns the fields of the Milestone `key` with the row `row`, sealed by
/// `seal` if any: its imported Batches come first, then those the hub filed.
fn milestone_detail(index: &Index, key: &str, row: &Value, seal: Option<&Seal>) -> EntityDetail {
    let fields = fields(row);
    let mut batches = texts(row.get("converted").and_then(|c| c.get("batches")));
    batches.extend(index.milestone_batches(key).iter().map(ToString::to_string));
    EntityDetail::Milestone(MilestoneDetail {
        description: text(fields.get("description")),
        batches,
        sealed: seal.is_some(),
        imported_version: seal
            .and_then(|seal| seal.imported.as_ref())
            .and_then(|imported| imported.version.clone()),
    })
}

/// Returns the fields of the Task `key` with the row `row`. An imported legacy
/// Task keeps its criteria beside its record, a native one inside it.
fn task_detail(index: &Index, key: &str, row: &Value) -> EntityDetail {
    let fields = fields(row);
    let criteria = fields
        .get("criteria")
        .or_else(|| row.get("criteria"))
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |criteria| {
            criteria
                .iter()
                .filter_map(|criterion| {
                    Some(CriterionText {
                        id: text(criterion.get("id"))?,
                        text: text(criterion.get("text"))?,
                    })
                })
                .collect()
        });
    EntityDetail::Task(TaskDetail {
        intent: text(fields.get("intent")),
        priority: priority_of(index, key, fields),
        criteria,
        write_claims: texts(fields.get("write_claims")),
        // An imported Task calls it `effort`.
        effort_bucket: fields
            .get("effort_bucket")
            .or_else(|| fields.get("effort"))
            .and_then(|bucket| EffortBucket::deserialize(bucket).ok()),
    })
}

/// Returns the priority of the Task `key`: the one its `fields` state, as an
/// imported Task's do, else the one of the applied plan that filed it.
pub(crate) fn priority_of(index: &Index, key: &str, fields: &Value) -> Option<String> {
    text(fields.get("priority")).or_else(|| {
        let planned = serde_json::to_value(index.planned_task(key)?.priority).ok()?;
        text(Some(&planned))
    })
}

impl Record {
    fn new(
        project: &ProjectCode,
        group: EntityGroup,
        key: &str,
        mut row: Value,
        status: Option<String>,
        detail: EntityDetail,
    ) -> Self {
        let fields = fields(&row);
        let title = title_of(group, fields).or_else(|| {
            // An imported Batch keeps its legacy title among its legacy
            // references when its record states none.
            (group == EntityGroup::Batch)
                .then(|| text(row.get("legacy_refs")?.get("title")))
                .flatten()
        });
        let parent_key = parent_key_of(group, &row, fields);
        let revision = revision_of(&row, fields);
        let urn = text(fields.get("urn"))
            .or_else(|| urn_of(project, group, key).map(|urn| urn.to_string()));
        if let (Value::Object(map), Some(status)) = (&mut row, &status) {
            map.insert("status".to_owned(), Value::String(status.clone()));
        }
        Self {
            key: key.to_owned(),
            row,
            status,
            title,
            urn,
            parent_key,
            revision,
            detail,
        }
    }

    /// Returns the record's address as the entity reads answer it: the
    /// stored one, spelled as stored, when it parses, else the one built
    /// from its key.
    fn typed_urn(&self, project: &ProjectCode, group: EntityGroup) -> Option<Urn> {
        self.urn
            .as_deref()
            .and_then(|urn| Urn::verbatim(urn).ok())
            .or_else(|| urn_of(project, group, &self.key))
    }

    /// Returns the record's title as the entity reads answer it: a pending
    /// action's is its question, which a projection row states as a fact
    /// instead.
    fn shown_title(&self, group: EntityGroup) -> Option<String> {
        if group == EntityGroup::Action {
            return text(fields(&self.row).get("question"));
        }
        self.title.clone()
    }

    /// Returns the record as `entity.show` answers it.
    fn entity(self, project: &ProjectCode, group: EntityGroup) -> EntityRecord {
        EntityRecord {
            urn: self.typed_urn(project, group),
            title: self.shown_title(group),
            key: self.key,
            revision: self.revision,
            status: self.status,
            parent: self.parent_key,
            detail: self.detail,
        }
    }

    /// Returns the record as an `entity.list` row.
    fn summary(&self, project: &ProjectCode, group: EntityGroup) -> EntitySummary {
        EntitySummary {
            key: self.key.clone(),
            urn: self.typed_urn(project, group),
            revision: self.revision,
            status: self.status.clone(),
            title: self.shown_title(group),
            parent: self.parent_key.clone(),
        }
    }
}

/// Returns the fields a stored row states: a native row states them
/// itself, an imported legacy row inside its `record`.
pub(crate) fn fields(row: &Value) -> &Value {
    match row.get("record") {
        Some(record @ Value::Object(_)) if row.get("urn").is_none() => record,
        _ => row,
    }
}

/// Returns `value` when it is a non-blank string.
fn text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.trim().is_empty())
        .map(|text| text.trim().to_owned())
}

/// Returns the non-blank strings of the array `value`.
fn texts(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |items| {
            items.iter().filter_map(|item| text(Some(item))).collect()
        })
}

/// Returns the status a stored row states beside its fields.
fn stored_status(row: &Value) -> Option<String> {
    text(row.get("status"))
}

/// Returns the title a record states: a Task's title, else the label of
/// its intent; an open question's question; any other record's title, so
/// a pending action, whose question is a fact of its row, has none.
fn title_of(group: EntityGroup, fields: &Value) -> Option<String> {
    match group {
        EntityGroup::Task => text(fields.get("title"))
            .or_else(|| text(fields.get("intent")).map(|intent| derived_title(&intent))),
        EntityGroup::Question => text(fields.get("question")),
        EntityGroup::Action
        | EntityGroup::Milestone
        | EntityGroup::Plan
        | EntityGroup::Batch
        | EntityGroup::Run
        | EntityGroup::Track
        | EntityGroup::Decision
        | EntityGroup::Release => text(fields.get("title")),
    }
}

/// Returns the title an untitled Task reads from its intent: the label
/// before the first `": "`, else the whole intent, cut at a word boundary
/// with a closing ellipsis when longer than a title may be.
fn derived_title(intent: &str) -> String {
    let label = intent.split_once(": ").map_or(intent, |(label, _)| label);
    let text = if label.is_empty() { intent } else { label };
    if text.chars().count() <= DERIVED_TITLE_MAX {
        return text.to_owned();
    }
    let cut: String = text.chars().take(DERIVED_TITLE_MAX - 1).collect();
    let next_is_space = text
        .chars()
        .nth(DERIVED_TITLE_MAX - 1)
        .is_some_and(char::is_whitespace);
    let cut = match cut.rsplit_once(' ') {
        Some((head, _)) if !next_is_space => head.to_owned(),
        _ => cut,
    };
    format!("{}\u{2026}", cut.trim_end())
}

/// Returns the key of the record a row is filed under: the key the
/// importer resolved, which follows a moved key, else the last segment of
/// the stored reference.
pub(crate) fn parent_key_of(group: EntityGroup, row: &Value, fields: &Value) -> Option<String> {
    let (converted, stored) = match group {
        EntityGroup::Milestone => ("track", "primary_track_ref"),
        EntityGroup::Plan | EntityGroup::Batch => ("milestone", "milestone_ref"),
        EntityGroup::Task => ("batch", "batch_ref"),
        EntityGroup::Run
        | EntityGroup::Track
        | EntityGroup::Decision
        | EntityGroup::Action
        | EntityGroup::Release
        | EntityGroup::Question => return None,
    };
    text(row.get("converted").and_then(|c| c.get(converted))).or_else(|| {
        text(fields.get(stored))
            .and_then(|urn| {
                urn.trim_end_matches('/')
                    .rsplit('/')
                    .next()
                    .map(str::to_owned)
            })
            .filter(|key| !key.is_empty())
    })
}

/// Returns a record's revision: its own positive one, else one plus each
/// continuation move an imported record made.
fn revision_of(row: &Value, fields: &Value) -> u64 {
    fields
        .get("revision")
        .and_then(Value::as_u64)
        .filter(|revision| *revision > 0)
        .unwrap_or_else(|| {
            1 + row
                .get("continuation")
                .and_then(Value::as_array)
                .map_or(0, |moves| moves.len() as u64)
        })
}

/// Returns the active Milestone, where its Batch stands and the open Tasks of
/// `index`. `driver` is the repository's `dispatch.driver`.
fn native_status(
    index: &Index,
    project: &ProjectCode,
    runs: RunsLoaded,
    driver: DispatchDriver,
) -> NativeStatus {
    let active = MilestoneStatus::Active.as_str();
    let active_milestone = records(index, project, EntityGroup::Milestone, runs)
        .into_iter()
        .find(|milestone| milestone.status.as_deref() == Some(active))
        .map(|milestone| milestone.key);
    let open_tasks: Vec<String> = index
        .tasks()
        .filter(|(_, status)| {
            !CLOSED_TASK_STATUSES
                .iter()
                .any(|closed| closed.as_str() == *status)
        })
        .map(|(key, _)| key.to_owned())
        .collect();
    NativeStatus {
        active_milestone,
        open_task_count: open_tasks.len() as u64,
        open_tasks,
        batch: batch::progress(index, runs, project, driver),
    }
}

/// Returns the cursor of `index`: the `seq` of its last `state` record.
#[must_use]
pub fn cursor(index: &Index) -> String {
    index.last_seq().unwrap_or(0).to_string()
}

/// Runs `read` on the index of `state` on the blocking pool, after the
/// repository's run stream is loaded, so `read` may answer Runs.
///
/// # Errors
///
/// Returns [`RpcError::Internal`] when the run stream cannot be loaded
/// and when the read panicked.
pub async fn read_index<T, R>(state: Arc<RepoState>, read: R) -> Result<T, RpcError>
where
    T: Send + 'static,
    R: FnOnce(&Index, &ProjectCode, RunsLoaded) -> T + Send + 'static,
{
    let runs = state
        .load_runs()
        .await
        .map_err(|error| RpcError::Internal(error.to_string()))?;
    tokio::task::spawn_blocking(move || state.read(|index| read(index, state.project(), runs)))
        .await
        .map_err(|error| RpcError::Internal(error.to_string()))
}

/// The outcome of a read: its typed answer, or a domain refusal.
type Outcome<T> = Result<T, Refusal>;

/// Answers `outcome` of `operation`: the typed answer, or a result with
/// `status: "refused"` for a domain refusal.
fn answer<T: Serialize>(operation: &str, outcome: Outcome<T>) -> Result<Value, RpcError> {
    match outcome {
        Ok(answer) => result(&answer),
        Err(Refusal::Domain(error)) => result(&Refused {
            status: RefusedStatus::Refused,
            operation: operation.to_owned(),
            errors: vec![error],
        }),
        Err(Refusal::Internal(message)) => Err(RpcError::Internal(message)),
    }
}

/// Returns the refusal of a key no record of `group` holds: of the wrong
/// kind when another group holds it, not found otherwise.
fn missing(
    index: &Index,
    project: &ProjectCode,
    group: EntityGroup,
    key: &str,
    runs: RunsLoaded,
) -> Refusal {
    let holder = EntityGroup::ALL.into_iter().find(|other| {
        *other != group
            && records(index, project, *other, runs)
                .iter()
                .any(|record| record.key == key)
    });
    let (code, message, remediation) = holder.map_or_else(
        || {
            (
                ErrorCode::IdentityNotFound,
                format!("no {} {key} in this repository", noun(group)),
                format!("list the keys with eawf {} list", group.as_str()),
            )
        },
        |holder| {
            (
                ErrorCode::IdentityKindMismatch,
                format!("{key} is a {}, not a {}", noun(holder), noun(group)),
                format!("read it with eawf {} show {key}", holder.as_str()),
            )
        },
    );
    Refusal::Domain(DomainError {
        code,
        message,
        entity_ref: Some(key.to_owned()),
        guard: None,
        remediation,
    })
}

/// Answers one record of one group.
fn show(call: Call) -> Reply {
    Box::pin(async move {
        let EntityShowParams { cwd, group, key } = params(call.params)?;
        let state = match repo_for(&call.hub, &cwd).await {
            Ok(state) => state,
            Err(refusal) => return answer("entity.show", Outcome::<()>::Err(refusal)),
        };
        let outcome = read_index(state, move |index, project, runs| {
            records(index, project, group, runs)
                .into_iter()
                .find(|record| record.key == key)
                .map(|record| EntityShowResult {
                    record: record.entity(project, group),
                })
                .ok_or_else(|| missing(index, project, group, &key, runs))
        })
        .await?;
        answer("entity.show", outcome)
    })
}

/// Answers a summary row of every record of one group.
fn list(call: Call) -> Reply {
    Box::pin(async move {
        let EntityListParams { cwd, group } = params(call.params)?;
        let state = match repo_for(&call.hub, &cwd).await {
            Ok(state) => state,
            Err(refusal) => return answer("entity.list", Outcome::<()>::Err(refusal)),
        };
        let listed = read_index(state, move |index, project, runs| EntityListResult {
            group,
            rows: records(index, project, group, runs)
                .iter()
                .map(|record| record.summary(project, group))
                .collect(),
        })
        .await?;
        result(&listed)
    })
}

/// Returns `time` as an RFC 3339 UTC timestamp to the second.
///
/// # Errors
///
/// Returns [`RpcError::Internal`] for a time before 1970 or past year
/// 9999, which no timestamp form holds.
fn timestamp(time: SystemTime) -> Result<UtcTimestamp, RpcError> {
    let clock = |error: &dyn std::fmt::Display| RpcError::Internal(format!("clock: {error}"));
    let seconds = time
        .duration_since(UNIX_EPOCH)
        .map_err(|error| clock(&error))?
        .as_secs();
    eawf_layout::civil::rfc3339_seconds(seconds)
        .parse()
        .map_err(|error| clock(&error))
}

/// Answers the hub's counters and, for a `cwd`, the active Milestone and
/// the open Tasks of the repository it lies in; without one, the event
/// cursor is the newest of the open repositories.
fn status(call: Call) -> Reply {
    Box::pin(async move {
        let StatusParams { cwd } = params(call.params)?;
        let (last_event_id, native) = match cwd {
            None => match newest_cursor(&call.hub).await {
                Ok(cursor) => (cursor, None),
                Err(refusal) => return answer("daemon.status", Outcome::<()>::Err(refusal)),
            },
            Some(cwd) => {
                let state = match repo_for(&call.hub, &cwd).await {
                    Ok(state) => state,
                    Err(refusal) => return answer("daemon.status", Outcome::<()>::Err(refusal)),
                };
                let driver = batch::driver(&call.hub, &state).await;
                read_index(state, move |index, project, runs| {
                    let native = native_status(index, project, runs, driver);
                    (cursor(index), Some(native))
                })
                .await?
            }
        };
        let started = call.hub.started_at;
        result(&StatusResult {
            pid: std::process::id(),
            version: env!("CARGO_PKG_VERSION").to_owned(),
            protocol_version: PROTOCOL.to_owned(),
            started_at: timestamp(started)?,
            uptime_seconds: started.elapsed().unwrap_or_default().as_secs_f64(),
            last_event_id,
            native,
        })
    })
}

/// The newest event cursor of the registered repositories the hub has
/// open and ready, `0` when none is: the hub keeps one event log per
/// repository, so a status that names none reports the furthest one.
///
/// # Errors
///
/// Refuses as the registry read does, and with the reason an open
/// repository cannot be reached, such as a drain in progress.
async fn newest_cursor(hub: &Arc<Hub>) -> Result<String, Refusal> {
    let ready: Vec<ProjectCode> = hub
        .repos
        .loaded()
        .into_iter()
        .filter(|(_, phase)| *phase == Phase::Ready)
        .map(|(code, _)| code)
        .collect();
    let mut newest = 0;
    for entry in hub.registry.list()? {
        if !ready.contains(&entry.code) {
            continue;
        }
        let repo = Repo {
            main_root: entry.main_root,
            class: Class::Managed,
        };
        let state = hub
            .repos
            .open(&entry.code, &repo)
            .await
            .map_err(|error| Refusal::Internal(error.to_string()))?;
        newest = newest.max(state.read(|index| index.last_seq().unwrap_or(0)));
    }
    Ok(newest.to_string())
}

/// Answers one route of the closed set: an entity route here, any other
/// by the aggregate routes.
fn projection(call: Call) -> Reply {
    Box::pin(async move {
        let read: RouteReadParams = validated(call.params)?;
        let owner = routes::ROUTES
            .iter()
            .find(|(route, _)| *route == read.route)
            .map(|(_, owner)| *owner)
            .ok_or_else(|| {
                RpcError::InvalidParams(format!("route {} is not one of the 25 routes", read.route))
            })?;
        match owner {
            Owner::Entity => {
                let state = match repo_for(&call.hub, &read.cwd).await {
                    Ok(state) => state,
                    Err(refusal) => {
                        return answer("projection.read", Outcome::<()>::Err(refusal));
                    }
                };
                let one_run = read.route == "run.detail" && read.key.is_some();
                let mut outcome = read_index(Arc::clone(&state), move |index, project, runs| {
                    routes::entity::read(index, project, &read, runs)
                })
                .await?;
                if let Ok(shown) = &mut outcome
                    && one_run
                {
                    add_error_output(&state, shown).await?;
                }
                answer("projection.read", outcome.map_err(Refusal::Domain))
            }
            Owner::Aggregate => routes::aggregate::read(&call.hub, read).await,
        }
    })
}

/// Adds the recorded error output of its worker to the row of each Run in
/// `shown` that ended without completing. The index keeps no such text, so
/// the repository's run log is read for it.
///
/// # Errors
///
/// Returns [`RpcError::Internal`] when the log cannot be read.
async fn add_error_output(state: &RepoState, shown: &mut RouteProjection) -> Result<(), RpcError> {
    let ended = [RunStatus::Failed, RunStatus::Cancelled].map(RunStatus::as_str);
    for row in &mut shown.rows {
        if !row
            .status
            .value
            .as_deref()
            .is_some_and(|s| ended.contains(&s))
        {
            continue;
        }
        let log = state.repo().runtime_path(RuntimeKind::Log);
        let run = row.key.clone();
        let text = tokio::task::spawn_blocking(move || {
            let mut text = String::new();
            replay_runs(&log, |record| {
                if let Payload::Inline(Body::RunError(error)) = record.payload
                    && error.code == error_output::CODE
                    && error.run.as_str() == run
                {
                    text.push_str(&error.message);
                }
            })
            .map(|()| text)
        })
        .await
        .map_err(|error| RpcError::Internal(error.to_string()))?
        .map_err(|error| RpcError::Internal(error.to_string()))?;
        if !text.is_empty() {
            row.facts.insert(ERROR_OUTPUT_FACT.to_owned(), text);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use serde_json::json;

    use super::{
        EffortBucket, EntityDetail, Index, derived_title, fields, revision_of, task_detail,
        timestamp,
    };

    #[test]
    fn derived_title_takes_the_label_and_cuts_a_long_intent_at_a_word() {
        assert_eq!(derived_title("Wire the leaf: details"), "Wire the leaf");
        assert_eq!(derived_title("no label here"), "no label here");
        let long = "word ".repeat(30);
        let title = derived_title(long.trim());
        assert!(title.ends_with('\u{2026}'));
        assert!(title.chars().count() <= 80);
        assert!(!title.contains("wor\u{2026}"));
        let one_word = "x".repeat(100);
        assert_eq!(derived_title(&one_word).chars().count(), 80);
    }

    #[test]
    fn task_detail_shows_the_stored_effort_bucket_and_none_without_a_known_one() {
        let shown = |row: &serde_json::Value| {
            let EntityDetail::Task(task) = task_detail(&Index::default(), "ABC-0001", row) else {
                unreachable!("a Task's fields are of the Task group")
            };
            task.effort_bucket
        };
        let native = json!({"urn": "u", "effort_bucket": "XS"});
        assert_eq!(shown(&native), Some(EffortBucket::Xs));
        let imported = json!({"record": {"effort_bucket": "XL"}});
        assert_eq!(shown(&imported), Some(EffortBucket::Xl));
        for bucket in [json!(null), json!("XXL"), json!(3)] {
            assert_eq!(shown(&json!({"urn": "u", "effort_bucket": bucket})), None);
        }
        assert_eq!(shown(&json!({"urn": "u"})), None);
    }

    #[test]
    fn revision_reads_the_own_revision_else_counts_continuation_moves() {
        let native = json!({"urn": "u", "revision": 5});
        assert_eq!(revision_of(&native, fields(&native)), 5);
        let legacy = json!({"record": {"title": "t"}, "continuation": [1, 2]});
        assert_eq!(revision_of(&legacy, fields(&legacy)), 3);
        let bare = json!({"key": "RUN-00000001"});
        assert_eq!(revision_of(&bare, fields(&bare)), 1);
    }

    #[test]
    fn timestamp_spells_1970_01_01_leap_day_and_year_end() {
        let at = |seconds: u64| {
            timestamp(UNIX_EPOCH + Duration::from_secs(seconds))
                .map(|stamp| stamp.as_str().to_owned())
                .unwrap_or_default()
        };
        assert_eq!(at(0), "1970-01-01T00:00:00Z");
        assert_eq!(at(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(at(1_798_761_599), "2026-12-31T23:59:59Z");
        assert!(timestamp(UNIX_EPOCH - Duration::from_secs(1)).is_err());
    }
}
