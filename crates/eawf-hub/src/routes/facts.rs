//! The facts of an entity row: what its stored record states beyond its
//! status, as the 0.7.4 projection model each route keeps declares them.
//!
//! A fact is a string; a blank one is left out. Facts that count Runs are
//! not stated, since an imported repository holds no Run ledger.

use std::collections::BTreeMap;

use eawf_model::entity_read::EntityGroup;
use eawf_model::plan::CriterionSpec;
use eawf_store::record::EntityRow;
use serde_json::Value;

use crate::index::{EntityKind, Index};
use crate::ops::read::{Record, collection, fields as stored_fields, parent_key_of, priority_of};

/// The fact prefix of the criteria of a Task, numbered from 1.
const CRITERION_FACT: &str = "criterion.";

/// The fact prefix of the gates of a Task, numbered from 1.
const GATE_FACT: &str = "gate.";

/// The fact prefixes of a pending action's dispositions, by principal.
const ANSWERED_FACT: &str = "answered.";
const SNOOZED_FACT: &str = "snoozed.";
const ACTED_FACT: &str = "acted.";

/// Returns the facts of `record` of `group` in `index`.
#[must_use]
pub fn row_facts(index: &Index, group: EntityGroup, record: &Record) -> BTreeMap<String, String> {
    let fields = stored_fields(&record.row);
    let mut facts = Facts::default();
    match group {
        EntityGroup::Task => task_facts(index, &record.key, fields, &mut facts),
        EntityGroup::Batch => batch_facts(index, &record.key, fields, &mut facts),
        EntityGroup::Track => facts.put("target_date", text(fields.get("target_date"))),
        EntityGroup::Milestone => {
            let planned = index.planned_milestone(&record.key);
            let planned = planned.and_then(|planned| planned.target_date.clone());
            facts.put("target_date", planned.or(text(fields.get("target_date"))));
        }
        EntityGroup::Action => action_facts(index, fields, &mut facts),
        EntityGroup::Question => question_facts(fields, &mut facts),
        EntityGroup::Release => {
            for name in ["tag", "sha", "channel", "release_record_id"] {
                facts.put(name, text(fields.get(name)));
            }
        }
        EntityGroup::Plan | EntityGroup::Run | EntityGroup::Decision => {}
    }
    facts.0
}

/// The facts of one row, blanks left out.
#[derive(Default)]
struct Facts(BTreeMap<String, String>);

impl Facts {
    fn put(&mut self, name: &str, value: Option<String>) {
        if let Some(value) = value.filter(|value| !value.is_empty()) {
            self.0.insert(name.to_owned(), value);
        }
    }
}

/// What a Task states: its due scope, priority, active Run, Batch,
/// criteria, gates, dependencies and write claims.
fn task_facts(index: &Index, key: &str, fields: &Value, facts: &mut Facts) {
    facts.put("due", key_of(fields.get("due_scope")));
    facts.put("updated_at", text(fields.get("updated_at")));
    facts.put("priority", priority_of(index, key, fields));
    facts.put("run", key_of(fields.get("active_run_ref")));
    facts.put("batch", text(fields.get("batch")));
    facts.put(
        "integrated",
        text(fields.pointer("/integrated_binding/head_sha")),
    );
    if let Some(criteria) = fields.get("criteria").and_then(Value::as_array)
        && !criteria.is_empty()
    {
        facts.put("criteria", Some(criteria.len().to_string()));
        let planned = index
            .planned_task(key)
            .map_or(&[][..], |task| task.criteria.as_slice());
        for (place, criterion) in criteria.iter().enumerate() {
            facts.put(
                &format!("{CRITERION_FACT}{}", place + 1),
                criterion_text(
                    criterion,
                    planned.iter().find(|planned| criterion["id"] == planned.id),
                ),
            );
        }
    }
    if let Some(gates) = fields.get("gates").and_then(Value::as_array) {
        for (place, gate) in gates.iter().enumerate() {
            facts.put(&format!("{GATE_FACT}{}", place + 1), gate_text(gate));
        }
    }
    if let Some(depends_on) = fields.get("depends_on").and_then(Value::as_array) {
        let keys: Vec<String> = depends_on.iter().filter_map(|r| key_of(Some(r))).collect();
        facts.put("depends_on", Some(keys.join(",")));
    }
    if let Some(claims) = fields.get("write_claims").and_then(Value::as_array) {
        let claims: Vec<String> = claims.iter().filter_map(|c| text(Some(c))).collect();
        facts.put("write_claims", Some(claims.join(",")));
    }
    if fields.get("exclusive") == Some(&Value::Bool(true)) {
        facts.put("exclusive", Some("true".to_owned()));
    }
}

/// One criterion as `<id> · <kind> · <gates> · <text>`; a waived one
/// runs no gate. The row of a Task that a plan filed does not hold the kind,
/// which `planned` states.
fn criterion_text(criterion: &Value, planned: Option<&CriterionSpec>) -> Option<String> {
    if !criterion.is_object() {
        return None;
    }
    let gates: Vec<&str> = criterion
        .get("gate_ids")
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |gates| {
            gates.iter().filter_map(Value::as_str).collect()
        });
    let stated = if text(criterion.get("waiver_reason")).is_some() {
        "waived".to_owned()
    } else if gates.is_empty() {
        "no gate".to_owned()
    } else {
        format!("gates {}", gates.join(","))
    };
    let part = |name: &str| text(criterion.get(name)).unwrap_or_else(|| "?".to_owned());
    let kind = planned.map_or_else(|| part("kind"), |planned| planned.kind.clone());
    Some([part("id"), kind, stated, part("text")].join(" · "))
}

/// One gate as `<id> · <argv>`, the arguments parted by spaces.
fn gate_text(gate: &Value) -> Option<String> {
    let argv: Vec<&str> = gate
        .get("argv")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    Some(format!("{} · {}", text(gate.get("id"))?, argv.join(" ")))
}

/// What a Batch states: where it merges, the head it was bound at, its
/// Tasks, repository and Track, and that Track's active-Batch ceiling.
fn batch_facts(index: &Index, key: &str, fields: &Value, facts: &mut Facts) {
    let track = chain(index, EntityGroup::Batch, key).remove("track");
    // A Batch the hub filed lands on the branch of its Milestone.
    let branch = index.batch_milestone(key).and_then(|milestone| {
        let row = index.row(EntityKind::Milestone, milestone.as_str())?;
        if let EntityRow::Milestone(row) = row {
            row.branch.clone()
        } else {
            None
        }
    });
    facts.put(
        "target_branch",
        text(fields.get("target_branch")).or(branch),
    );
    facts.put(
        "head",
        text(fields.pointer("/current_head_binding/head_sha")),
    );
    facts.put("updated_at", text(fields.get("updated_at")));
    facts.put("failure", text(fields.pointer("/failure/message")));
    facts.put(
        "tasks",
        fields
            .get("task_refs")
            .and_then(Value::as_array)
            .map(Vec::len)
            .or_else(|| Some(index.batch_tasks(key).len()).filter(|count| *count > 0))
            .map(|count| count.to_string()),
    );
    facts.put("repository", key_of(fields.get("repository_ref")));
    let ceiling = track.as_deref().and_then(|track| {
        let row = index.entity(collection(EntityGroup::Track), track)?;
        stored_fields(row)
            .pointer("/policy/wip/active_batches_per_repo")
            .and_then(Value::as_u64)
            .map(|ceiling| ceiling.to_string())
    });
    facts.put("track", track);
    facts.put("active_batches_per_repo", ceiling);
}

/// What a pending action states, and where its subject sits.
fn action_facts(index: &Index, fields: &Value, facts: &mut Facts) {
    let subject_ref = text(fields.get("subject_ref"));
    facts.put("kind", text(fields.get("kind")));
    facts.put("question", text(fields.get("question")));
    facts.put(
        "requested_by",
        text(fields.pointer("/requested_by/principal_id")),
    );
    facts.put("created_at", text(fields.get("created_at")));
    facts.put("subject", subject_ref.as_deref().and_then(last_key));
    for row in fields
        .get("dispositions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(who) = row.get("principal_id").and_then(Value::as_str) else {
            continue;
        };
        let answered = match (text(row.get("outcome")), text(row.get("option_id"))) {
            (Some(outcome), Some(option)) => Some(format!("{outcome} {option}")),
            _ => None,
        };
        facts.put(&format!("{ANSWERED_FACT}{who}"), answered);
        facts.put(
            &format!("{SNOOZED_FACT}{who}"),
            text(row.get("snoozed_until")),
        );
        facts.put(&format!("{ACTED_FACT}{who}"), text(row.get("acted_at")));
    }
    let Some(subject_ref) = subject_ref else {
        return;
    };
    let parts: Vec<&str> = subject_ref.trim_end_matches('/').rsplitn(3, '/').collect();
    let (Some(subject), Some(kind), Some(_)) = (parts.first(), parts.get(1), parts.get(2)) else {
        return;
    };
    let group = match *kind {
        "track" => EntityGroup::Track,
        "milestone" => EntityGroup::Milestone,
        "batch" => EntityGroup::Batch,
        "task" => EntityGroup::Task,
        "run" => EntityGroup::Run,
        _ => return,
    };
    facts.put("subject_kind", Some((*kind).to_owned()));
    facts.put(kind, Some((*subject).to_owned()));
    for (name, key) in chain(index, group, subject) {
        facts.put(&name, Some(key));
    }
}

/// What an open question states: what it was asked under, when, and what
/// it offers.
fn question_facts(fields: &Value, facts: &mut Facts) {
    facts.put("kind", Some("question".to_owned()));
    facts.put("subject", key_of(fields.get("scope_ref")));
    facts.put("question", text(fields.get("question")));
    if fields.get("blocking") == Some(&Value::Bool(true)) {
        facts.put("blocking", Some("yes".to_owned()));
    }
    facts.put(
        "options",
        fields
            .get("options")
            .and_then(Value::as_array)
            .filter(|options| !options.is_empty())
            .map(|options| options.len().to_string()),
    );
    facts.put("created_at", text(fields.get("created_at")));
}

/// Every record `key` of `group` is filed under, by collection name: a
/// Task's Batch, Milestone and Track, up the chain the stored rows name.
fn chain(index: &Index, group: EntityGroup, key: &str) -> BTreeMap<String, String> {
    let mut found = BTreeMap::new();
    let mut at = (group, key.to_owned());
    loop {
        let up = match at.0 {
            EntityGroup::Run => EntityGroup::Task,
            EntityGroup::Task => EntityGroup::Batch,
            EntityGroup::Batch => EntityGroup::Milestone,
            EntityGroup::Milestone => EntityGroup::Track,
            EntityGroup::Plan
            | EntityGroup::Track
            | EntityGroup::Decision
            | EntityGroup::Action
            | EntityGroup::Release
            | EntityGroup::Question => break,
        };
        let parent = match index.entity(collection(at.0), &at.1) {
            Some(row) => parent_key_of(at.0, row, stored_fields(row)),
            None => admitted_parent(index, at.0, &at.1),
        };
        let Some(parent) = parent else {
            break;
        };
        found.insert(collection(up).to_owned(), parent.clone());
        at = (up, parent);
    }
    found
}

/// Returns the key of the record that the row of `key` of `group`, which
/// the hub admitted, is filed under; `None` when it has none.
fn admitted_parent(index: &Index, group: EntityGroup, key: &str) -> Option<String> {
    let kind = if group == EntityGroup::Milestone {
        EntityKind::Milestone
    } else if group == EntityGroup::Batch {
        EntityKind::Batch
    } else if group == EntityGroup::Task {
        EntityKind::Task
    } else {
        return None;
    };
    match index.row(kind, key)? {
        EntityRow::Milestone(row) => Some(row.track.to_string()),
        EntityRow::Batch(row) => Some(row.milestone.to_string()),
        EntityRow::Task(row) => row.batch.as_ref().map(ToString::to_string),
        EntityRow::Track(_) | EntityRow::Run(_) => None,
    }
}

/// Returns `value` when it is a non-blank string.
fn text(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Returns the entity key a URN reference ends in.
fn key_of(value: Option<&Value>) -> Option<String> {
    text(value).as_deref().and_then(last_key)
}

/// Returns the last segment of the URN `text`.
fn last_key(text: &str) -> Option<String> {
    text.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
}
