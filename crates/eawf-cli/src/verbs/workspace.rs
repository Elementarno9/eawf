//! `eawf workspace`: add, show, list and change workspaces.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;

use clap::{Args, Subcommand};
use eawf_cli::decode::Answer;
use eawf_model::error::ErrorCode;
use eawf_model::projection::{ProjectionRow, RouteProjection};
use eawf_model::repo_ops::{
    WorkspaceCreateParams, WorkspaceMembershipParams, WorkspaceRecord, WorkspaceResult,
};
use eawf_store::import::shadow::ShadowFolders;

use super::Invocation;
use super::repo::{fact, fallback, route_read};
use crate::cli::{print_envelope, print_text};
use crate::hub_call::{self, Hub, Retry, idempotency_key, refusal, refuse};
use crate::usage::Failure;

/// The cursor of an answer that reads no repository.
const NO_CURSOR: &str = "0";

/// The verbs of `eawf workspace`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Add a workspace.
    Add(Add),
    /// Print one workspace.
    Show(Show),
    /// List the workspaces.
    List,
    /// Print the status of every repository of a workspace.
    Status(Status),
    /// Add and remove the repositories of a workspace.
    #[command(subcommand)]
    Member(MemberCommand),
}

/// Arguments of `eawf workspace add`.
#[derive(Debug, Args)]
pub struct Add {
    /// The workspace key, shaped like a project code.
    #[arg(value_name = "KEY")]
    pub key: String,

    /// A registered project code to make a member; at least one.
    #[arg(long = "member", value_name = "CODE", required = true)]
    pub members: Vec<String>,

    /// The display title, at most 72 characters.
    #[arg(long, value_name = "TITLE")]
    pub title: Option<String>,

    /// The idempotency key of a retried call.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf workspace show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The workspace's name.
    #[arg(value_name = "WORKSPACE")]
    pub workspace: String,
}

/// Arguments of `eawf workspace status`.
#[derive(Debug, Args)]
pub struct Status {
    /// The workspace key; the workspace of the current repository when
    /// absent.
    #[arg(value_name = "KEY")]
    pub key: Option<String>,
}

/// The verbs of `eawf workspace member`.
#[derive(Debug, Subcommand)]
pub enum MemberCommand {
    /// Add a repository to a workspace.
    Add(Member),
    /// Remove a repository from a workspace.
    Remove(Member),
}

/// Arguments of `eawf workspace member add` and `remove`.
#[derive(Debug, Args)]
pub struct Member {
    /// The workspace key.
    #[arg(value_name = "KEY")]
    pub key: String,

    /// The project code to add or remove.
    #[arg(value_name = "CODE")]
    pub code: String,

    /// The idempotency key of a retried call.
    #[command(flatten)]
    pub retry: Retry,
}

/// Runs `eawf workspace` and its verbs.
///
/// # Errors
///
/// Returns a usage error for an unusable working directory or instance
/// name, or for `status` without a key outside a registered repository;
/// [`Failure::Exit`] with the exit status of a refused or unanswered
/// operation; and a defect when the outcome cannot be printed.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Add(args) => {
            let params = WorkspaceCreateParams {
                idempotency_key: idempotency_key(invocation, args.retry.idempotency_key),
                record: WorkspaceRecord {
                    key: args.key,
                    title: args.title,
                    members: args.members,
                },
            };
            Hub::connect(invocation)?.finish("workspace.add", &params, print_workspace)
        }
        Command::Member(member) => {
            let (args, adding) = match member {
                MemberCommand::Add(args) => (args, true),
                MemberCommand::Remove(args) => (args, false),
            };
            let (add, remove) = if adding {
                (vec![args.code], Vec::new())
            } else {
                (Vec::new(), vec![args.code])
            };
            let params = WorkspaceMembershipParams {
                idempotency_key: idempotency_key(invocation, args.retry.idempotency_key),
                key: args.key,
                add,
                remove,
            };
            Hub::connect(invocation)?.finish("workspace.member", &params, print_workspace)
        }
        Command::Show(args) => {
            let params = route_read(invocation, "workspace", Some(args.workspace))?;
            Hub::connect(invocation)?.finish("projection.read", &params, |answer, out| {
                let Answer::Projection(projection) = answer else {
                    return fallback(answer, out);
                };
                for row in &projection.rows {
                    writeln!(
                        out,
                        "{} {}",
                        row.key,
                        row.status.value.as_deref().unwrap_or("unknown")
                    )?;
                }
                Ok(())
            })
        }
        Command::List => {
            let params = route_read(invocation, "repo.list", None)?;
            Hub::connect(invocation)?.finish("projection.read", &params, |answer, out| {
                let Answer::Projection(projection) = answer else {
                    return fallback(answer, out);
                };
                print_workspaces(&projection.rows, out)
            })
        }
        Command::Status(args) => status(args, invocation),
    }
}

/// Runs `eawf workspace status`: the member rows of the named workspace,
/// or of the workspace the current repository belongs to, the repository
/// itself when it belongs to none; none for a shadow import, which has no
/// registry row.
fn status(args: Status, invocation: &Invocation) -> Result<(), Failure> {
    let mut hub = Hub::connect(invocation)?;
    let key = match args.key {
        Some(key) => key,
        None => {
            let repo = hub_call::repository(invocation)?;
            let listed = hub.ask(
                "projection.read",
                &route_read(invocation, "repo.list", None)?,
            )?;
            let Answer::Projection(listed) = listed else {
                return Err(Failure::Defect(format!(
                    "repo.list answered no projection: {listed:?}"
                )));
            };
            let main_root = repo.main_root.to_string_lossy();
            let Some(row) = listed
                .rows
                .iter()
                .find(|row| row.facts.get("main_root").map(String::as_str) == Some(&main_root))
            else {
                if is_shadow(invocation, &repo.main_root)? {
                    return print_no_workspace(invocation);
                }
                return Err(refuse(
                    invocation,
                    vec![refusal(
                        ErrorCode::RepoNotRegistered,
                        format!("{main_root} is not registered on this instance"),
                        None,
                        "run eawf repo add ., or name the workspace: eawf workspace status <KEY>",
                    )],
                ));
            };
            row.facts
                .get("workspace")
                .cloned()
                .unwrap_or_else(|| row.key.clone())
        }
    };
    let params = route_read(invocation, "workspace", Some(key))?;
    hub.finish("projection.read", &params, |answer, out| {
        let Answer::Projection(projection) = answer else {
            return fallback(answer, out);
        };
        print_member_rows(&projection.rows, out)
    })
}

/// Whether `main_root` is a shadow import of the instance's hub home,
/// which is no registration and so belongs to no workspace.
///
/// # Errors
///
/// Returns the failure of an instance name that does not parse.
fn is_shadow(invocation: &Invocation, main_root: &Path) -> Result<bool, Failure> {
    let (_, roots) = hub_call::instance(invocation)?;
    Ok(main_root
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|code| ShadowFolders::new(&roots.hub_home, code).live == main_root))
}

/// Prints the status of a repository that belongs to no workspace and
/// has no registry row: no member rows.
///
/// # Errors
///
/// Returns the defect of an envelope that does not serialize.
fn print_no_workspace(invocation: &Invocation) -> Result<(), Failure> {
    if invocation.json {
        return print_envelope(
            &invocation.verb,
            RouteProjection {
                route: "workspace".to_owned(),
                cursor: NO_CURSOR.to_owned(),
                rows: Vec::new(),
            },
        );
    }
    let mut text = Vec::new();
    print_member_rows(&[], &mut text).map_err(|error| Failure::Defect(error.to_string()))?;
    print_text(&String::from_utf8_lossy(&text));
    Ok(())
}

/// Prints a workspace as written, or as deleted once its last member
/// left.
fn print_workspace(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let Answer::Workspace(WorkspaceResult { workspace, .. }) = answer else {
        return fallback(answer, out);
    };
    if workspace.members.is_empty() {
        return writeln!(
            out,
            "workspace {} deleted: it has no member left",
            workspace.key
        );
    }
    let members: Vec<&str> = workspace.members.iter().map(|code| code.as_str()).collect();
    writeln!(out, "workspace {}: {}", workspace.key, members.join(", "))
}

/// Prints each workspace with its members, from the `repo.list` rows.
fn print_workspaces(rows: &[ProjectionRow], out: &mut dyn Write) -> io::Result<()> {
    let mut workspaces: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for row in rows {
        if let Some(key) = row.facts.get("workspace") {
            workspaces.entry(key).or_default().push(&row.key);
        }
    }
    if workspaces.is_empty() {
        return writeln!(out, "no workspace is registered");
    }
    for (key, members) in workspaces {
        writeln!(out, "{key}: {}", members.join(", "))?;
    }
    Ok(())
}

/// Prints one line per member: code, state, Milestone, the open counts
/// and the flags, under a header.
fn print_member_rows(rows: &[ProjectionRow], out: &mut dyn Write) -> io::Result<()> {
    writeln!(
        out,
        "{:<16} {:<10} {:<10} {:>5} {:>5} {:>9} FLAGS",
        "CODE", "STATE", "MILESTONE", "TASKS", "RUNS", "QUESTIONS"
    )?;
    for row in rows {
        writeln!(
            out,
            "{:<16} {:<10} {:<10} {:>5} {:>5} {:>9} {}",
            row.key,
            row.status.value.as_deref().unwrap_or("unknown"),
            fact(row, "milestone"),
            fact(row, "tasks_open"),
            fact(row, "runs_live"),
            fact(row, "questions_open"),
            fact(row, "flags")
        )?;
    }
    Ok(())
}
