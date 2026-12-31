//! The entity projection routes: one Milestone, Batch, Task, Run or Track,
//! and the history, home and search views over the same records.
//!
//! Each route renders whole collections of the index, in render order and
//! then by key, as 0.7.4 built them. A `key` narrows a detail route to
//! that record and every record filed under it, directly or through
//! another row of the route; a list route lists every record whatever the
//! key, and leaves out the DROPPED Tasks, as 0.7.4 did.

use std::collections::BTreeSet;

use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::ProjectCode;
use eawf_model::status::{Lifecycle as _, TaskStatus};

use crate::index::{EntityKind, Index, RunsLoaded};
use eawf_model::entity_read::EntityGroup;
use eawf_model::projection::{ProjectionRow, RouteProjection, RouteReadParams, TruthField};
use eawf_store::record::EntityRow;

use crate::ops::read::{Record, collection, cursor, records};
use crate::routes::facts::row_facts;

/// The collections every diagnostics route reads across.
const CORPUS: &[EntityGroup] = &[
    EntityGroup::Track,
    EntityGroup::Milestone,
    EntityGroup::Batch,
    EntityGroup::Task,
    EntityGroup::Run,
];

/// The routes that list every record of their collections, as 0.7.4
/// listed them: a `key` does not narrow them.
const LIST_ROUTES: [&str; 4] = ["milestone", "history", "history.diff", "search"];

/// The Task statuses home leaves out: a Task that never entered delivery.
const HOME_HIDDEN: [TaskStatus; 3] = [TaskStatus::Draft, TaskStatus::Deferred, TaskStatus::Dropped];

/// Returns the groups `route` renders, in render order; none for a route
/// of the aggregate module.
fn collections(route: &str) -> &'static [EntityGroup] {
    match route {
        "batch.detail" => &[EntityGroup::Batch, EntityGroup::Task, EntityGroup::Run],
        "history" | "history.diff" | "search" => CORPUS,
        "milestone" => &[
            EntityGroup::Milestone,
            EntityGroup::Batch,
            EntityGroup::Task,
        ],
        "milestone.acceptance" => &[EntityGroup::Milestone],
        "run.detail" => &[EntityGroup::Run],
        "scope.home" => &[
            EntityGroup::Track,
            EntityGroup::Milestone,
            EntityGroup::Batch,
            EntityGroup::Task,
        ],
        "task.detail" => &[EntityGroup::Task, EntityGroup::Run],
        "track" => &[
            EntityGroup::Track,
            EntityGroup::Milestone,
            EntityGroup::Batch,
        ],
        _ => &[],
    }
}

/// Answers the entity route `read.route` from the index of `project`,
/// whose run stream `runs` proves loaded.
///
/// # Errors
///
/// Refuses with `schema_validation_failed` a `window`, which only the
/// windowed routes read, and a `filter` on any route but `search`; with
/// `identity_not_found` a `key` no row of the route holds.
pub fn read(
    index: &Index,
    project: &ProjectCode,
    read: &RouteReadParams,
    runs: RunsLoaded,
) -> Result<RouteProjection, DomainError> {
    let route = read.route.as_str();
    let groups = collections(route);
    if read.window.is_some() {
        return Err(invalid(
            route,
            "window",
            "send window only to run.transcript or library.item",
        ));
    }
    if read.filter.is_some() && route != "search" {
        return Err(invalid(route, "filter", "send filter only to search"));
    }
    let mut rows: Vec<ProjectionRow> = groups
        .iter()
        .flat_map(|group| {
            records(index, project, *group, runs)
                .into_iter()
                .filter(move |record| shown(route, *group, record))
                .map(move |record| row(index, route, *group, record))
        })
        .collect();
    if let Some(filter) = read.filter.as_deref() {
        let needle = filter.to_lowercase();
        rows.retain(|row| {
            row.key.to_lowercase().contains(&needle)
                || row
                    .title
                    .as_deref()
                    .is_some_and(|title| title.to_lowercase().contains(&needle))
        });
    }
    if let Some(key) = read
        .key
        .as_deref()
        .filter(|_| !LIST_ROUTES.contains(&route))
    {
        rows = narrowed(rows, key).ok_or_else(|| DomainError {
            code: ErrorCode::IdentityNotFound,
            message: format!("no record {key} in route {route}"),
            entity_ref: Some(key.to_owned()),
            guard: None,
            remediation: "read the route without key to list its records".to_owned(),
        })?;
    }
    if let Some(limit) = read.limit {
        rows.truncate(limit as usize);
    }
    Ok(RouteProjection {
        route: route.to_owned(),
        cursor: cursor(index),
        rows,
    })
}

/// Returns the refusal of a parameter `field` that `route` does not read.
fn invalid(route: &str, field: &str, remediation: &str) -> DomainError {
    DomainError {
        code: ErrorCode::SchemaValidationFailed,
        message: format!("route {route} reads no {field}"),
        entity_ref: Some(field.to_owned()),
        guard: None,
        remediation: remediation.to_owned(),
    }
}

/// Whether `route` renders `record` of `group`: home leaves out the Tasks
/// that never entered delivery, and a list route the DROPPED ones.
fn shown(route: &str, group: EntityGroup, record: &Record) -> bool {
    let is = |status: TaskStatus| record.status.as_deref() == Some(status.as_str());
    if group != EntityGroup::Task {
        return true;
    }
    if route == "scope.home" {
        return !HOME_HIDDEN.iter().any(|hidden| is(*hidden));
    }
    !(LIST_ROUTES.contains(&route) && is(TaskStatus::Dropped))
}

/// Returns `record` as a row of `route`.
fn row(index: &Index, route: &str, group: EntityGroup, record: Record) -> ProjectionRow {
    let mut facts = row_facts(index, group, &record);
    if route == "milestone.acceptance"
        && let Some(seal) = index.seal(&record.key)
    {
        facts.insert("tasks".to_owned(), seal.tasks.len().to_string());
        facts.insert("approvals".to_owned(), seal.approvals.len().to_string());
        if let Some(imported) = &seal.imported {
            facts.insert("imported_from".to_owned(), "0.7.4".to_owned());
            if let Some(version) = &imported.version {
                facts.insert("version".to_owned(), version.as_str().to_owned());
            }
        }
    }
    let assignee_ref = (group == EntityGroup::Action)
        .then(|| {
            record
                .row
                .get("assignee_ref")
                .and_then(|value| value.as_str())
        })
        .flatten()
        .map(str::to_owned);
    let (title, batch) = admitted_fields(index, group, &record.key);
    ProjectionRow {
        status: TruthField::status(
            record.status.as_deref(),
            record.urn.as_deref(),
            record.revision,
        ),
        key: record.key,
        urn: record.urn,
        collection: collection(group).to_owned(),
        revision: record.revision,
        title: record.title.or(title),
        parent_key: record.parent_key.or(batch),
        assignee_ref,
        suspension_reason: None,
        facts,
    }
}

/// Returns the title of the Batch `key` and the Batch of the Task `key`
/// that the hub admitted; `None` for a record of another group and an
/// imported one, whose own row states them.
fn admitted_fields(
    index: &Index,
    group: EntityGroup,
    key: &str,
) -> (Option<String>, Option<String>) {
    if group == EntityGroup::Batch
        && let Some(EntityRow::Batch(row)) = index.row(EntityKind::Batch, key)
    {
        return (row.title.clone(), None);
    }
    if group == EntityGroup::Task
        && let Some(EntityRow::Task(row)) = index.row(EntityKind::Task, key)
    {
        return (None, row.batch.as_ref().map(ToString::to_string));
    }
    (None, None)
}

/// Returns the rows of `key` and of every record filed under it through
/// the rows themselves; `None` when no row is `key`.
fn narrowed(rows: Vec<ProjectionRow>, key: &str) -> Option<Vec<ProjectionRow>> {
    if !rows.iter().any(|row| row.key == key) {
        return None;
    }
    let mut kept = BTreeSet::from([key.to_owned()]);
    // Each pass keeps the rows filed under a kept row; the chain is at
    // most Track, Milestone, Batch, Task deep.
    loop {
        let before = kept.len();
        for row in &rows {
            if row
                .parent_key
                .as_ref()
                .is_some_and(|parent| kept.contains(parent))
            {
                kept.insert(row.key.clone());
            }
        }
        if kept.len() == before {
            break;
        }
    }
    Some(
        rows.into_iter()
            .filter(|row| kept.contains(&row.key))
            .collect(),
    )
}
