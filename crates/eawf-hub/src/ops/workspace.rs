//! The `workspace` operations: add a workspace and change its members,
//! and the membership rules the `repo` operations share with them.
//!
//! A repository belongs to at most one workspace. Membership is kept on
//! both sides of the registry, in the workspace's sorted `members` and in
//! the entry's `workspace`, and every change here moves both at once.

use std::collections::BTreeMap;

use eawf_model::error::{ErrorCode, OkStatus};
use eawf_model::keys::ProjectCode;
use eawf_model::repo_ops::{
    DomainEnvelope, WorkspaceCreateParams, WorkspaceMembershipParams, WorkspaceRecord,
    WorkspaceResult, WorkspaceView,
};
use eawf_store::registry::{Registry, Workspace};

use super::{Call, Method, Reply, params};
use crate::registry::{Refusal, answer};

/// The methods this module serves.
pub const METHODS: &[Method] = &[
    Method {
        name: "workspace.add",
        handler: add,
    },
    Method {
        name: "workspace.member",
        handler: member,
    },
];

/// The longest workspace title, in characters.
const TITLE_MAX: usize = 72;

/// Returns the envelope of a registry change made by `operation`.
fn registry_envelope(operation: &str) -> DomainEnvelope {
    DomainEnvelope {
        status: OkStatus::Ok,
        operation: operation.to_owned(),
        revision_before: None,
        revision_after: None,
        result: None,
        warnings: Vec::new(),
        errors: Vec::new(),
        links: BTreeMap::new(),
    }
}

/// Returns the answer form of the registry workspace `workspace`.
fn workspace_answer(workspace: &Workspace) -> WorkspaceView {
    WorkspaceView {
        key: workspace.key.clone(),
        title: workspace.title.clone(),
        charter: workspace.charter.clone(),
        members: workspace.members.clone(),
    }
}

/// Creates a workspace with its members.
fn add(call: Call) -> Reply {
    Box::pin(async move {
        let request: WorkspaceCreateParams = params(call.params)?;
        answer(call.hub, "workspace.add", move |task| {
            task.update(|registry| create(registry, &request.record))
        })
        .await
    })
}

/// Adds and removes members of a workspace.
fn member(call: Call) -> Reply {
    Box::pin(async move {
        let request: WorkspaceMembershipParams = params(call.params)?;
        answer(call.hub, "workspace.member", move |task| {
            task.update(|registry| change_members(registry, &request))
        })
        .await
    })
}

/// Checks `record` whole, then adds it to `registry`.
fn create(registry: &mut Registry, record: &WorkspaceRecord) -> Result<WorkspaceResult, Refusal> {
    let key = workspace_key(&record.key)?;
    if registry.workspaces.contains_key(key.as_str()) {
        return Err(Refusal::new(
            ErrorCode::WorkspaceAlreadyRegistered,
            format!("workspace {key} is registered already"),
            format!("add members with eawf workspace member add {key} <CODE>"),
        ));
    }
    if let Some(title) = &record.title
        && title.chars().count() > TITLE_MAX
    {
        return Err(Refusal::new(
            ErrorCode::SchemaValidationFailed,
            format!("the title of workspace {key} is longer than {TITLE_MAX} characters"),
            "",
        ));
    }
    if record.members.is_empty() {
        return Err(Refusal::new(
            ErrorCode::SchemaValidationFailed,
            format!("workspace {key} needs at least one member"),
            "",
        ));
    }
    let mut members = Vec::with_capacity(record.members.len());
    for text in &record.members {
        let code = registered(registry, text)?;
        not_elsewhere(registry, &key, &code)?;
        members.push(code);
    }
    registry.workspaces.insert(
        key.as_str().to_owned(),
        Workspace {
            key: key.clone(),
            title: record.title.clone(),
            charter: None,
            members: Vec::new(),
        },
    );
    for code in &members {
        join(registry, &key, code);
    }
    Ok(WorkspaceResult {
        workspace: workspace_answer(&registry.workspaces[key.as_str()]),
        envelope: registry_envelope("workspace.add"),
        replayed: false,
    })
}

/// Checks every member of `request` first, then applies the removals and
/// the additions; a workspace left with no member is deleted.
fn change_members(
    registry: &mut Registry,
    request: &WorkspaceMembershipParams,
) -> Result<WorkspaceResult, Refusal> {
    let key = workspace_key(&request.key)?;
    let Some(mut workspace) = registry.workspaces.get(key.as_str()).cloned() else {
        return Err(Refusal::new(
            ErrorCode::WorkspaceNotRegistered,
            format!("workspace {key} is not registered"),
            format!("create it with eawf workspace add {key} --member <CODE>"),
        ));
    };
    let mut removals = Vec::with_capacity(request.remove.len());
    for text in &request.remove {
        match workspace.members.iter().find(|code| code.as_str() == text) {
            Some(code) => removals.push(code.clone()),
            None => {
                return Err(Refusal::new(
                    ErrorCode::ProjectNotMember,
                    format!("{text} is not a member of workspace {key}"),
                    "",
                ));
            }
        }
    }
    let mut additions = Vec::with_capacity(request.add.len());
    for text in &request.add {
        let code = registered(registry, text)?;
        not_elsewhere(registry, &key, &code)?;
        additions.push(code);
    }
    for code in &removals {
        workspace.members.retain(|member| member != code);
        if let Some(entry) = registry.repos.get_mut(code.as_str()) {
            entry.workspace = None;
        }
    }
    for code in &additions {
        if let Err(at) = workspace
            .members
            .binary_search_by(|member| member.as_str().cmp(code.as_str()))
        {
            workspace.members.insert(at, code.clone());
        }
        if let Some(entry) = registry.repos.get_mut(code.as_str()) {
            entry.workspace = Some(key.clone());
        }
    }
    if workspace.members.is_empty() {
        registry.workspaces.remove(key.as_str());
    } else {
        registry
            .workspaces
            .insert(key.as_str().to_owned(), workspace.clone());
    }
    Ok(WorkspaceResult {
        workspace: workspace_answer(&workspace),
        envelope: registry_envelope("workspace.member"),
        replayed: false,
    })
}

/// Parses a workspace key, which has the project-code shape.
///
/// # Errors
///
/// Returns a `schema_validation_failed` refusal for any other text.
pub(crate) fn workspace_key(text: &str) -> Result<ProjectCode, Refusal> {
    text.parse().map_err(|error: eawf_model::keys::KeyError| {
        Refusal::new(ErrorCode::SchemaValidationFailed, error.to_string(), "")
    })
}

/// Returns the code `text` names when it is registered on this instance.
fn registered(registry: &Registry, text: &str) -> Result<ProjectCode, Refusal> {
    match registry.repos.get(text) {
        Some(entry) => Ok(entry.code.clone()),
        None => Err(Refusal::new(
            ErrorCode::RepoNotRegistered,
            format!("{text} is not registered on this instance"),
            "run eawf repo add <path>",
        )),
    }
}

/// Refuses `code` when it belongs to a workspace other than `key`.
///
/// # Errors
///
/// Returns a `cross_workspace_mutation_forbidden` refusal naming the other
/// workspace.
pub(crate) fn not_elsewhere(
    registry: &Registry,
    key: &ProjectCode,
    code: &ProjectCode,
) -> Result<(), Refusal> {
    let other = registry
        .workspaces
        .values()
        .find(|workspace| workspace.key != *key && workspace.members.contains(code));
    match other {
        Some(workspace) => Err(Refusal::new(
            ErrorCode::CrossWorkspaceMutationForbidden,
            format!("{code} is a member of workspace {}", workspace.key),
            format!(
                "remove it first with eawf workspace member remove {} {code}",
                workspace.key
            ),
        )),
        None => Ok(()),
    }
}

/// Adds `code` to the existing workspace `key`, keeping the members sorted
/// without repeats, and names the workspace in the code's entry.
pub(crate) fn join(registry: &mut Registry, key: &ProjectCode, code: &ProjectCode) {
    if let Some(workspace) = registry.workspaces.get_mut(key.as_str())
        && let Err(at) = workspace
            .members
            .binary_search_by(|member| member.as_str().cmp(code.as_str()))
    {
        workspace.members.insert(at, code.clone());
    }
    if let Some(entry) = registry.repos.get_mut(code.as_str()) {
        entry.workspace = Some(key.clone());
    }
}

/// Removes `code` from the workspace it belongs to, deleting a workspace
/// left with no member, and clears the workspace of the code's entry.
pub(crate) fn detach(registry: &mut Registry, code: &ProjectCode) {
    registry.workspaces.retain(|_, workspace| {
        workspace.members.retain(|member| member != code);
        !workspace.members.is_empty()
    });
    if let Some(entry) = registry.repos.get_mut(code.as_str()) {
        entry.workspace = None;
    }
}
