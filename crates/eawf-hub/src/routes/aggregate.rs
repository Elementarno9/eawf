//! The aggregate projection routes: views over many records or over
//! sources outside the entity index, each row in the shape of an entity
//! row with the route's further fields as facts. A fact the source cannot
//! state is absent, never blank. A route whose source the hub does not
//! hold yet (transcripts, job folders, memory notes, hosting facts, doctor
//! checks, rule records) answers no rows.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_config::catalogue::CATALOGUE;
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_config::verbs;
use eawf_layout::{CacheKind, Class, LocalKind, Repo, RuntimeKind};
use eawf_model::entity_read::EntityGroup;
use eawf_model::error::{DomainError, ErrorCode, RefusedStatus};
use eawf_model::projection::{ProjectionRow, RouteProjection, RouteReadParams, TruthField};
use eawf_model::release::{ReleaseCacheFile, TargetStatus};
use eawf_model::repo_ops::RepoEntry;
use eawf_model::status::{BatchStatus, Lifecycle as _, MilestoneStatus};
use eawf_store::record::{EntityRow, Notice};
use eawf_store::registry::{self as store, Registry};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::git_observer::{Head, RefSnapshot};
use crate::index::{EntityKind, Index, RunsLoaded, is_terminal};
use crate::jsonrpc::RpcError;
use crate::ops::read::{Record, collection, cursor, records};
use crate::ops::release::cache_version;
use crate::ops::result;
use crate::registry::{Refusal, Refused};
use crate::repo_state::{Phase, RepoState};
use crate::resolve::repo_for;
use crate::routes::facts::row_facts;
use crate::server::Hub;
use crate::snapshot::{STATUS_FILE, Status, last_milestone};

/// The groups whose records are questions for the operator.
pub(crate) const QUESTION_GROUPS: [EntityGroup; 2] = [EntityGroup::Action, EntityGroup::Question];

/// The statuses a waiting question carries, in any letter case: `open`
/// on a legacy open question, `WAITING` on a pending action.
const WAITING: [&str; 2] = ["open", "waiting"];

/// The collection and status of an inbox notice's `attention` row; a
/// cleared notice has no row.
const NOTICE_COLLECTION: &str = "notice";
const NOTICE_STATUS: &str = "open";

/// The revision of a row that is no entity record and has none of its
/// own: the first.
const FIRST_REVISION: u64 = 1;

/// The cursor of a route over the registry, which no log orders.
const NO_CURSOR: &str = "0";

/// The most lines a `library.item` window answers.
const LIBRARY_LINES_MAX: u32 = 200;

/// The age in days after which a member without activity is flagged
/// `idle_14d`.
const IDLE_DAYS: i64 = 14;

/// The seconds of one day.
const DAY: u64 = 86_400;

/// How much of a log file's end is read to find its last line; a longer
/// last line reads the whole file.
const TAIL: u64 = 64 * 1_024;

/// The extension of a log segment file.
const LOG_EXTENSION: &str = "jsonl";

/// The legacy collection a workspace row counts.
const BATCH_COLLECTION: &str = "batch";

/// The window of a windowed route read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RouteWindow {
    /// `library.item`: lines of one file of a library item.
    LibraryItem(LibraryItemWindow),
    /// `run.transcript`: the lines of one block.
    TranscriptBody(TranscriptBody),
    /// `run.transcript`: index entries around an anchor.
    Transcript(TranscriptWindow),
}

/// The window of a `library.item` read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LibraryItemWindow {
    /// The library item.
    pub key: String,
    /// One of the item's files, relative to its job folder.
    pub file: String,
    /// The first line answered, from 1.
    pub from_line: u32,
    /// How many lines, at most 200.
    pub lines: u32,
}

/// The body window of a `run.transcript` read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptBody {
    /// The Run.
    pub run: String,
    /// The block.
    pub seq: u64,
    /// The first line answered, from 1.
    pub from_line: u32,
    /// How many lines.
    pub lines: u32,
}

/// The index window of a `run.transcript` read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TranscriptWindow {
    /// The Run.
    pub run: String,
    /// The lane read; `None` reads every lane.
    #[serde(default)]
    pub lane: Option<String>,
    /// A filter over the entries.
    #[serde(default)]
    pub filter: Option<String>,
    /// The block the window is centred on; `None` anchors at the end.
    #[serde(default)]
    pub anchor_seq: Option<u64>,
    /// How many entries before the anchor.
    #[serde(default)]
    pub before: Option<u32>,
    /// How many entries after the anchor.
    #[serde(default)]
    pub after: Option<u32>,
}

/// Answers the aggregate route of `read`: its rows at the repository's
/// cursor, or the refused envelope of a domain refusal.
///
/// # Errors
///
/// Returns [`RpcError::Internal`] when a file or program the route reads
/// fails. A request the route does not take is a domain refusal with
/// `schema_validation_failed`: a window on a route other than
/// `run.transcript` and `library.item` or a window of the wrong shape, a
/// `library.item` window over 200 lines, a filter on a route other than
/// `library`, and a `workspace` read without its key.
pub async fn read(hub: &Arc<Hub>, read: RouteReadParams) -> Result<Value, RpcError> {
    let outcome = match check(&read) {
        Err(refusal) => Err(Refusal::Domain(refusal)),
        Ok(()) => match read.route.as_str() {
            "repo.list" => {
                let owned = Arc::clone(hub);
                blocking(move || repo_list(&owned)).await
            }
            "workspace" => workspace(hub, read.key.clone().unwrap_or_default()).await,
            "worktrees" => worktrees(hub, &read.cwd).await,
            route => {
                let route = route.to_owned();
                match repo_for(hub, &read.cwd).await {
                    Err(refusal) => Err(refusal),
                    Ok(state) => match state.load_runs().await {
                        Err(error) => Err(Refusal::Internal(error.to_string())),
                        Ok(runs) => {
                            blocking(move || {
                                repo_route(&route, &state, &state.repo().main_root, runs)
                            })
                            .await
                        }
                    },
                }
            }
        },
    };
    let limit = read.limit.map_or(usize::MAX, |limit| limit as usize);
    render(
        "projection.read",
        outcome.map(|mut projection| {
            projection.rows.truncate(limit);
            projection
        }),
    )
}

/// Refuses what an aggregate route does not take.
fn check(read: &RouteReadParams) -> Result<(), DomainError> {
    let route = read.route.as_str();
    if read.filter.is_some() && route != "library" {
        return Err(invalid(
            route,
            "filter",
            "send filter only to search or library",
        ));
    }
    if let Some(window) = &read.window {
        let window: RouteWindow = serde_json::from_value(window.clone()).map_err(|error| {
            invalid(
                route,
                "window",
                &format!("send a window of run.transcript or library.item: {error}"),
            )
        })?;
        match (route, window) {
            ("run.transcript", RouteWindow::Transcript(_) | RouteWindow::TranscriptBody(_)) => {}
            ("library.item", RouteWindow::LibraryItem(window)) => {
                if window.lines > LIBRARY_LINES_MAX {
                    return Err(invalid(
                        route,
                        "window",
                        &format!("ask for at most {LIBRARY_LINES_MAX} lines"),
                    ));
                }
            }
            _ => {
                return Err(invalid(
                    route,
                    "window",
                    "send window only to run.transcript or library.item",
                ));
            }
        }
    }
    if route == "workspace" && read.key.is_none() {
        return Err(invalid(route, "key", "send the workspace key"));
    }
    Ok(())
}

/// Returns the refusal of a parameter `field` that `route` does not take
/// as sent.
fn invalid(route: &str, field: &str, remediation: &str) -> DomainError {
    DomainError {
        code: ErrorCode::SchemaValidationFailed,
        message: format!("route {route} does not take this {field}"),
        entity_ref: Some(field.to_owned()),
        guard: None,
        remediation: remediation.to_owned(),
    }
}

/// Builds the projection of a repository route from the index, whose run
/// stream `runs` proves loaded, and the files of the repository at `root`.
fn repo_route(
    route: &str,
    state: &RepoState,
    root: &Path,
    runs: RunsLoaded,
) -> Result<RouteProjection, Refusal> {
    let (cursor, rows) = state.read(|index| {
        let project = state.project();
        let rows = match route {
            "activity" => records(index, project, EntityGroup::Run, runs)
                .into_iter()
                .map(|record| entity_row(index, EntityGroup::Run, record))
                .collect(),
            "attention" => QUESTION_GROUPS
                .iter()
                .flat_map(|group| {
                    records(index, project, *group, runs)
                        .into_iter()
                        .filter(is_waiting)
                        .map(|record| entity_row(index, *group, record))
                })
                .chain(index.notices(runs).values().map(notice_row))
                .collect(),
            "release" => records(index, project, EntityGroup::Release, runs)
                .into_iter()
                .map(|record| entity_row(index, EntityGroup::Release, record))
                .collect(),
            _ => Vec::new(),
        };
        (cursor(index), rows)
    });
    let rows = match route {
        "release" => with_cache(rows, root)?,
        "config" => config_rows(root)?,
        _ => rows,
    };
    Ok(RouteProjection {
        route: route.to_owned(),
        cursor,
        rows,
    })
}

/// Spells `record` of `group` as a projection row.
fn entity_row(index: &Index, group: EntityGroup, record: Record) -> ProjectionRow {
    let assignee_ref = (group == EntityGroup::Action)
        .then(|| record.row.get("assignee_ref").and_then(Value::as_str))
        .flatten()
        .map(str::to_owned);
    let mut facts = row_facts(index, group, &record);
    if group == EntityGroup::Release
        && let Some(milestones) = record.row.get("milestones").and_then(Value::as_array)
    {
        let keys: Vec<&str> = milestones.iter().filter_map(Value::as_str).collect();
        facts.insert("milestones".to_owned(), keys.join(","));
    }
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
        title: record.title,
        parent_key: record.parent_key,
        assignee_ref,
        suspension_reason: None,
        facts,
    }
}

/// Spells an inbox notice as an `attention` row: its text is the title,
/// its code and the address of its subject are facts.
fn notice_row(notice: &Notice) -> ProjectionRow {
    let mut facts = BTreeMap::from([("code".to_owned(), notice.code.clone())]);
    if let Some(subject) = &notice.subject {
        facts.insert("subject".to_owned(), subject.to_string());
    }
    plain_row(
        notice.key.clone(),
        NOTICE_COLLECTION,
        Some(NOTICE_STATUS),
        Some(notice.text.clone()),
        facts,
    )
}

/// Builds a row that is no entity record: it has no address, no parent
/// and its first revision.
fn plain_row(
    key: String,
    collection: &str,
    status: Option<&str>,
    title: Option<String>,
    facts: BTreeMap<String, String>,
) -> ProjectionRow {
    ProjectionRow {
        key,
        urn: None,
        collection: collection.to_owned(),
        revision: FIRST_REVISION,
        status: TruthField::status(status, None, FIRST_REVISION),
        title,
        parent_key: None,
        assignee_ref: None,
        suspension_reason: None,
        facts,
    }
}

/// Returns whether a question record waits for an answer.
pub(crate) fn is_waiting(record: &Record) -> bool {
    record.status.as_deref().is_some_and(|status| {
        WAITING
            .iter()
            .any(|waiting| status.eq_ignore_ascii_case(waiting))
    })
}

/// Adds to the release rows the release cache of the repository at
/// `root`: the tag, commit and targets of each cached version, and a row
/// for a cached version no seal names. A cached release is RELEASED once
/// every target is observed.
fn with_cache(rows: Vec<ProjectionRow>, root: &Path) -> Result<Vec<ProjectionRow>, Refusal> {
    let folder = repo_at(root)
        .local(LocalKind::Release)
        .map_err(|error| Refusal::internal("cannot open", root, error))?;
    let mut cached = BTreeMap::new();
    for entry in
        fs::read_dir(&folder).map_err(|error| Refusal::internal("cannot list", &folder, error))?
    {
        let path = entry
            .map_err(|error| Refusal::internal("cannot list", &folder, error))?
            .path();
        let Some(version) = cache_version(&path) else {
            continue;
        };
        let text = fs::read_to_string(&path)
            .map_err(|error| Refusal::internal("cannot read", &path, error))?;
        let file: ReleaseCacheFile = serde_json::from_str(&text)
            .map_err(|error| Refusal::internal("cannot parse", &path, error))?;
        cached.insert(version, file);
    }
    let mut by_version: BTreeMap<String, ProjectionRow> =
        rows.into_iter().map(|row| (row.key.clone(), row)).collect();
    for (version, file) in cached {
        let released = !file.targets.is_empty()
            && file
                .targets
                .iter()
                .all(|target| target.status == TargetStatus::Observed);
        let row = by_version.entry(version.clone()).or_insert_with(|| {
            plain_row(
                version.clone(),
                collection(EntityGroup::Release),
                released.then(|| MilestoneStatus::Released.as_str()),
                None,
                BTreeMap::new(),
            )
        });
        row.facts
            .insert("release_record_id".to_owned(), format!("REL-{version}"));
        row.facts.insert("tag".to_owned(), file.tag);
        row.facts.insert("sha".to_owned(), file.sha);
        let targets: Vec<String> = file
            .targets
            .iter()
            .map(|target| {
                format!(
                    "{}={}",
                    target.name,
                    serde_json::to_value(target.status)
                        .ok()
                        .and_then(|status| status.as_str().map(str::to_owned))
                        .unwrap_or_default()
                )
            })
            .collect();
        row.facts.insert("targets".to_owned(), targets.join(","));
    }
    Ok(by_version.into_values().collect())
}

/// Returns one row per effective configuration key of the repository at
/// `root`, from its repository and local files and the built-in values:
/// the status is the layer whose value won, and the facts the value as a
/// TOML literal and where it was written.
fn config_rows(root: &Path) -> Result<Vec<ProjectionRow>, Refusal> {
    let repository = read_optional(&root.join(Repo::CONFIG_REL))?;
    let local = read_optional(&root.join(Repo::LOCAL_CONFIG_REL))?;
    let inputs = LayerInputs {
        user: None,
        repository: repository.as_deref().map(|text| LayerText {
            file: Repo::CONFIG_REL,
            text,
        }),
        local: local.as_deref().map(|text| LayerText {
            file: Repo::LOCAL_CONFIG_REL,
            text,
        }),
    };
    let listing = match verbs::list(&CATALOGUE, &inputs, &BTreeMap::new(), None).document {
        Ok(envelope) => envelope.result,
        Err(refusal) => {
            return Err(refusal.errors.into_iter().next().map_or_else(
                || Refusal::Internal("the configuration does not load".to_owned()),
                Refusal::Domain,
            ));
        }
    };
    Ok(listing
        .keys
        .into_iter()
        .flat_map(|row| row.values)
        .map(|value| {
            let layer = serde_json::to_value(value.layer.layer)
                .ok()
                .and_then(|layer| layer.as_str().map(str::to_owned));
            let mut facts = BTreeMap::new();
            if let Some(literal) = value.value {
                facts.insert("value".to_owned(), literal.to_string());
            }
            if let Some(file) = value.layer.file {
                facts.insert("file".to_owned(), file);
            }
            if let Some(line) = value.layer.line {
                facts.insert("line".to_owned(), line.to_string());
            }
            if let Some(variable) = value.layer.variable {
                facts.insert("variable".to_owned(), variable.to_owned());
            }
            plain_row(value.key, "config", layer.as_deref(), None, facts)
        })
        .collect())
}

/// Returns one row per registration: its state as status, ready or
/// recovering when loaded, idle when not, missing when its main checkout
/// is gone.
fn repo_list(hub: &Hub) -> Result<RouteProjection, Refusal> {
    let loaded = hub.repos.loaded();
    let rows = hub
        .registry
        .list()?
        .into_iter()
        .map(|entry: RepoEntry| {
            let phase = loaded
                .iter()
                .find(|(code, _)| *code == entry.code)
                .map(|(_, phase)| *phase);
            let state = match phase {
                Some(phase) => phase_name(phase),
                None if entry.main_root.is_dir() => "idle",
                None => "missing",
            };
            let mut facts = BTreeMap::from([
                ("repo_id".to_owned(), entry.repo_id.to_string()),
                ("registered_at".to_owned(), entry.registered_at.to_string()),
                (
                    "main_root".to_owned(),
                    entry.main_root.display().to_string(),
                ),
            ]);
            if let Some(workspace) = &entry.workspace {
                facts.insert("workspace".to_owned(), workspace.to_string());
            }
            if let Some(common_dir) = &entry.common_dir {
                facts.insert("common_dir".to_owned(), common_dir.display().to_string());
            }
            plain_row(entry.code.to_string(), "repo", Some(state), None, facts)
        })
        .collect();
    Ok(RouteProjection {
        route: "repo.list".to_owned(),
        cursor: NO_CURSOR.to_owned(),
        rows,
    })
}

/// The name of a loaded repository's state.
const fn phase_name(phase: Phase) -> &'static str {
    match phase {
        Phase::Ready => "ready",
        Phase::Recovering => "recovering",
    }
}

/// What a workspace row knows of one member before its files are read.
struct Member {
    code: String,
    entry: Option<store::RepoEntry>,
    phase: Option<Phase>,
    state: Option<Arc<RepoState>>,
}

/// Answers the `workspace` route: one row per member of the workspace
/// `key`, in member order. A loaded member is read from its index, an
/// idle one from its persisted snapshot without starting its writer, and
/// a member whose main checkout is gone is flagged `missing`.
async fn workspace(hub: &Arc<Hub>, key: String) -> Result<RouteProjection, Refusal> {
    let owned = Arc::clone(hub);
    let (registry, loaded) = blocking(move || {
        owned
            .registry
            .read()
            .map(|registry| (registry, owned.repos.loaded()))
    })
    .await?;
    let codes = members(&registry, &key)?;
    let mut found = Vec::with_capacity(codes.len());
    for code in codes {
        let entry = registry.repos.get(&code).cloned();
        let phase = loaded
            .iter()
            .find(|(loaded, _)| loaded.as_str() == code)
            .map(|(_, phase)| *phase);
        // A ready member answers at once; no writer is started here.
        let state = match (&entry, phase) {
            (Some(entry), Some(Phase::Ready)) => hub
                .repos
                .open(&entry.code, &repo_at(&entry.main_root))
                .await
                .ok(),
            _ => None,
        };
        found.push(Member {
            code,
            entry,
            phase,
            state,
        });
    }
    blocking(move || {
        let today = days_now()?;
        let rows = found
            .iter()
            .map(|member| member_row(member, today))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(RouteProjection {
            route: "workspace".to_owned(),
            cursor: NO_CURSOR.to_owned(),
            rows,
        })
    })
    .await
}

/// Returns the member codes of the workspace `key`: the declared members,
/// or the repository itself when `key` is a project code registered with
/// no workspace.
///
/// # Errors
///
/// Refuses any other key with `workspace_not_registered`.
fn members(registry: &Registry, key: &str) -> Result<Vec<String>, Refusal> {
    if let Some(workspace) = registry.workspaces.get(key) {
        return Ok(workspace
            .members
            .iter()
            .map(|code| code.as_str().to_owned())
            .collect());
    }
    if registry
        .repos
        .get(key)
        .is_some_and(|entry| entry.workspace.is_none())
    {
        return Ok(vec![key.to_owned()]);
    }
    Err(Refusal::Domain(DomainError {
        code: ErrorCode::WorkspaceNotRegistered,
        message: format!("no workspace has the key {key}"),
        entity_ref: Some(key.to_owned()),
        guard: None,
        remediation: "run eawf repo list to see the workspaces".to_owned(),
    }))
}

/// Builds the row of one member; `today` is the current day since 1970.
/// Its status is the member's state, its title the project name, and its
/// facts the counts the spec names, each absent when unknown; `flags`
/// lists `missing` or `idle_14d`, the latter from the time of the last
/// log record only.
fn member_row(member: &Member, today: i64) -> Result<ProjectionRow, Refusal> {
    let Some(entry) = member
        .entry
        .as_ref()
        .filter(|entry| entry.main_root.is_dir())
    else {
        let facts = BTreeMap::from([("flags".to_owned(), "missing".to_owned())]);
        return Ok(plain_row(
            member.code.clone(),
            "workspace",
            Some("missing"),
            None,
            facts,
        ));
    };
    let repo = repo_at(&entry.main_root);
    let mut facts = match &member.state {
        Some(state) => state.read(|index| {
            let status = Status::of(index, &entry.code, String::new());
            let mut facts = counts(&status);
            facts.insert(
                "batches_in_flight".to_owned(),
                batches_in_flight(index).to_string(),
            );
            facts.remove("milestone");
            facts.remove("milestone_status");
            if let Some((key, status)) = milestone(index) {
                facts.insert("milestone".to_owned(), key);
                facts.insert("milestone_status".to_owned(), status);
            }
            facts
        }),
        None => read_snapshot(&repo)?
            .as_ref()
            .map(counts)
            .unwrap_or_default(),
    };
    let last_activity = last_activity_at(&repo)?;
    let idle = last_activity
        .as_deref()
        .and_then(days_of)
        .is_some_and(|day| today - day > IDLE_DAYS);
    if let Some(at) = last_activity {
        facts.insert("last_activity_at".to_owned(), at);
    }
    if idle {
        facts.insert("flags".to_owned(), "idle_14d".to_owned());
    }
    let state = member.phase.map_or("idle", phase_name);
    Ok(plain_row(
        member.code.clone(),
        "workspace",
        Some(state),
        project_name(&repo)?,
        facts,
    ))
}

/// Returns the counts of a status snapshot as facts.
fn counts(status: &Status) -> BTreeMap<String, String> {
    let mut facts = BTreeMap::from([
        ("tasks_open".to_owned(), status.tasks_open.to_string()),
        (
            "questions_open".to_owned(),
            status.questions_open.to_string(),
        ),
    ]);
    // Unknown until the member's run stream is first read.
    if let Some(live) = status.runs_live {
        facts.insert("runs_live".to_owned(), live.to_string());
    }
    if let Some(open) = &status.milestone {
        facts.insert("milestone".to_owned(), open.key.clone());
        facts.insert("milestone_status".to_owned(), open.status.clone());
    }
    facts
}

/// Returns the ACTIVE Milestone of `index` with its status, else the
/// newest PLANNED one; a sealed Milestone is neither.
fn milestone(index: &Index) -> Option<(String, String)> {
    let open = |status: MilestoneStatus| {
        last_milestone(index, status).map(|key| (key, status.as_str().to_owned()))
    };
    open(MilestoneStatus::Active).or_else(|| open(MilestoneStatus::Planned))
}

/// Counts the Batches, imported or admitted by the hub, whose current
/// status is past PLANNED and leaves a lifecycle edge.
fn batches_in_flight(index: &Index) -> usize {
    let imported = index
        .entities(BATCH_COLLECTION)
        .map(|(key, row)| (key, row.get("status").and_then(Value::as_str)));
    let admitted = index.created_rows().filter_map(|row| match row {
        EntityRow::Batch(row) => Some((row.key.as_str(), Some(row.status.as_str()))),
        EntityRow::Track(_) | EntityRow::Milestone(_) | EntityRow::Task(_) | EntityRow::Run(_) => {
            None
        }
    });
    imported
        .chain(admitted)
        .filter(|(key, stored)| {
            let status = index.moved_status(EntityKind::Batch, key).or(*stored);
            BatchStatus::ALL
                .iter()
                .find(|known| Some(known.as_str()) == status)
                .is_some_and(|known| *known != BatchStatus::Planned && !is_terminal(*known))
        })
        .count()
}

/// Returns the `project.name` of the repository file of `repo`; `None`
/// when the file names none or does not load.
fn project_name(repo: &Repo) -> Result<Option<String>, Refusal> {
    let Some(text) = read_optional(&repo.config())? else {
        return Ok(None);
    };
    let inputs = LayerInputs {
        repository: Some(LayerText {
            file: Repo::CONFIG_REL,
            text: &text,
        }),
        ..LayerInputs::default()
    };
    Ok(load::layers(&CATALOGUE, &inputs)
        .ok()
        .and_then(|layers| layers.repository)
        .and_then(|file| file.model.project.name)
        .map(|name| name.as_str().to_owned()))
}

/// Reads the persisted status snapshot of `repo`; `None` before one is
/// written.
fn read_snapshot(repo: &Repo) -> Result<Option<Status>, Refusal> {
    let path = repo
        .cache(CacheKind::Snapshot)
        .map_err(|error| Refusal::internal("cannot open", &repo.main_root, error))?
        .join(STATUS_FILE);
    read_optional(&path)?
        .map(|text| {
            serde_json::from_str(&text)
                .map_err(|error| Refusal::internal("cannot parse", &path, error))
        })
        .transpose()
}

/// Returns the write time of the last record appended to any log segment
/// of `repo`; `None` when the log holds none.
fn last_activity_at(repo: &Repo) -> Result<Option<String>, Refusal> {
    let folder = repo
        .runtime(RuntimeKind::Log)
        .map_err(|error| Refusal::internal("cannot open", &repo.main_root, error))?;
    let mut newest: Option<String> = None;
    for entry in
        fs::read_dir(&folder).map_err(|error| Refusal::internal("cannot list", &folder, error))?
    {
        let path = entry
            .map_err(|error| Refusal::internal("cannot list", &folder, error))?
            .path();
        if path
            .extension()
            .is_none_or(|extension| extension != LOG_EXTENSION)
        {
            continue;
        }
        let at = last_line(&path)?
            .and_then(|line| serde_json::from_str::<Value>(&line).ok())
            .and_then(|record| record.get("at").and_then(Value::as_str).map(str::to_owned));
        // Record times are RFC 3339 in UTC of one width, so text order is
        // time order.
        if at
            .as_ref()
            .is_some_and(|at| newest.as_ref().is_none_or(|newest| at > newest))
        {
            newest = at;
        }
    }
    Ok(newest)
}

/// Returns the last whole line of the file at `path`; `None` when it has
/// none. A last line without its line end is in flight and passed over.
fn last_line(path: &Path) -> Result<Option<String>, Refusal> {
    let fail = |error: std::io::Error| Refusal::internal("cannot read", path, error);
    let mut file = File::open(path).map_err(fail)?;
    let length = file.metadata().map_err(fail)?.len();
    let mut start = length.saturating_sub(TAIL);
    loop {
        file.seek(SeekFrom::Start(start)).map_err(fail)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(fail)?;
        let Some(end) = bytes.iter().rposition(|byte| *byte == b'\n') else {
            return Ok(None);
        };
        let body = &bytes[..end];
        match body.iter().rposition(|byte| *byte == b'\n') {
            Some(before) => {
                return Ok(Some(
                    String::from_utf8_lossy(&body[before + 1..]).into_owned(),
                ));
            }
            None if start == 0 => return Ok(Some(String::from_utf8_lossy(body).into_owned())),
            None => start = 0,
        }
    }
}

/// Returns a fresh ref snapshot of the repository `state` serves, the
/// source of every git fact a read answers: the live snapshot of the
/// repository's observer, re-checked when older than two seconds; `None`
/// for a shadow import, whose folder has no git of its own, so git run
/// there would answer for whatever repository holds the hub home.
///
/// # Errors
///
/// Answers [`Refusal::Internal`] when the tree was outside git when it
/// loaded, so it has no observer, or a check fails.
async fn git_snapshot(hub: &Hub, state: &RepoState) -> Result<Option<Arc<RefSnapshot>>, Refusal> {
    if crate::shadow::serves(hub, state) {
        return Ok(None);
    }
    let root = &state.repo().main_root;
    let observer = state
        .git()
        .ok_or_else(|| Refusal::internal("cannot read the refs of", root, "a tree outside git"))?;
    let snapshot = observer
        .fresh()
        .await
        .map_err(|error| Refusal::internal("cannot read the refs of", root, error))?;
    Ok(Some(snapshot))
}

/// Answers the `worktrees` route: one row per checkout of the repository,
/// the main checkout first, from a fresh ref snapshot. The status is
/// `attached` for a checkout on a branch and `detached` otherwise; a
/// shadow import has none.
async fn worktrees(hub: &Arc<Hub>, cwd: &Path) -> Result<RouteProjection, Refusal> {
    let state = repo_for(hub, cwd).await?;
    let snapshot = git_snapshot(hub, &state).await?;
    let mut seen = BTreeSet::new();
    let rows = snapshot
        .iter()
        .flat_map(|snapshot| snapshot.heads.iter())
        .filter(|head| seen.insert(head.worktree.clone()))
        .map(|head| {
            let (status, fact, value) = match &head.head {
                Head::Symbolic(name) => ("attached", "branch", name.clone()),
                Head::Detached(id) => ("detached", "detached_at", id.clone()),
            };
            let key = head.worktree.clone().unwrap_or_else(|| ".".to_owned());
            let facts = BTreeMap::from([(fact.to_owned(), value)]);
            plain_row(key, "worktree", Some(status), None, facts)
        })
        .collect();
    let cursor = state.read(cursor);
    Ok(RouteProjection {
        route: "worktrees".to_owned(),
        cursor,
        rows,
    })
}

/// Resolves the repository the client directory `cwd` lies in, then runs
/// `work` on the blocking pool with its state and the tree it serves, and
/// answers the outcome as [`render`] does.
///
/// # Errors
///
/// Returns [`RpcError::Internal`] for an internal failure and when `work`
/// panicked.
pub(crate) async fn answer_read<T, W>(
    hub: &Arc<Hub>,
    operation: &str,
    cwd: &Path,
    work: W,
) -> Result<Value, RpcError>
where
    T: Serialize + Send + 'static,
    W: FnOnce(&RepoState, &Path) -> Result<T, Refusal> + Send + 'static,
{
    let outcome = match repo_for(hub, cwd).await {
        Err(refusal) => Err(refusal),
        Ok(state) => blocking(move || work(&state, &state.repo().main_root)).await,
    };
    render(operation, outcome)
}

/// Runs `work` on the blocking pool.
async fn blocking<T, W>(work: W) -> Result<T, Refusal>
where
    T: Send + 'static,
    W: FnOnce() -> Result<T, Refusal> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Refusal::Internal(error.to_string()))?
}

/// Answers `outcome`: the typed result, or a result with `status:
/// "refused"` for a domain refusal.
///
/// # Errors
///
/// Returns [`RpcError::Internal`] for [`Refusal::Internal`].
fn render<T: Serialize>(operation: &str, outcome: Result<T, Refusal>) -> Result<Value, RpcError> {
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

fn repo_at(root: &Path) -> Repo {
    Repo {
        main_root: root.to_path_buf(),
        class: Class::Managed,
    }
}

/// Reads the file at `path`; `None` when it does not exist.
fn read_optional(path: &Path) -> Result<Option<String>, Refusal> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Refusal::internal("cannot read", path, error)),
    }
}

/// Returns the current day since 1970-01-01 in UTC.
fn days_now() -> Result<i64, Refusal> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Refusal::Internal(format!("system clock: {error}")))?
        .as_secs();
    i64::try_from(seconds / DAY)
        .map_err(|error| Refusal::Internal(format!("system clock: {error}")))
}

/// Returns the day since 1970-01-01 of an RFC 3339 time such as
/// `2026-12-20T10:00:00.000Z`; `None` when it does not start with a date.
fn days_of(time: &str) -> Option<i64> {
    let year: i64 = time.get(0..4)?.parse().ok()?;
    let month: i64 = time.get(5..7)?.parse().ok()?;
    let day: i64 = time.get(8..10)?.parse().ok()?;
    Some(eawf_layout::civil::days_from_civil(year, month, day))
}

#[cfg(test)]
mod tests {
    use super::days_of;

    #[test]
    fn days_of_counts_days_from_1970_01_01_across_leap_days() {
        assert_eq!(days_of("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(days_of("2000-02-29T12:00:00.000Z"), Some(11_016));
        assert_eq!(days_of("2026-12-31T23:59:59Z"), Some(20_818));
        assert_eq!(days_of("not a time"), None);
    }
}
