//! `eawf repo`: add, move, remove, prune, hand over and list repositories,
//! and the answer rendering the repository verbs share.

use std::io::{self, Write};
use std::path::PathBuf;

use clap::{Args, Subcommand};
use eawf_cli::decode::Answer;
use eawf_model::error::render_json;
use eawf_model::keys::ProjectCode;
use eawf_model::projection::{ProjectionRow, RouteReadParams};
use eawf_model::repo_ops::{
    RepoAddParams, RepoCodeParams, RepoHandoverParams, RepoMoveParams, RepoPruneParams,
};

use super::Invocation;
use crate::hub_call::{self, Hub, Retry, idempotency_key};
use crate::usage::{Failure, UsageError};

/// The verbs of `eawf repo`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Register a repository.
    Add(Add),
    /// Record that a repository moved.
    Move(Move),
    /// Unregister a repository.
    Remove(Remove),
    /// Unregister the repositories whose folders are gone.
    Prune(Prune),
    /// Hand a repository over to another instance.
    Handover(Handover),
    /// List the registered repositories.
    List,
}

/// Arguments of `eawf repo add`.
#[derive(Debug, Args)]
pub struct Add {
    /// Any folder of the repository; its main checkout is registered.
    #[arg(value_name = "PATH")]
    pub path: PathBuf,

    /// The idempotency key of a retried call.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf repo move`.
#[derive(Debug, Args)]
pub struct Move {
    /// The registered project code.
    #[arg(value_name = "CODE")]
    pub code: ProjectCode,

    /// The repository's new location.
    #[arg(value_name = "PATH")]
    pub path: PathBuf,

    /// The idempotency key of a retried call.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf repo remove`.
#[derive(Debug, Args)]
pub struct Remove {
    /// The registered project code.
    #[arg(value_name = "CODE")]
    pub code: ProjectCode,

    /// The idempotency key of a retried call.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf repo prune`.
#[derive(Debug, Args)]
pub struct Prune {
    /// Remove the missing entries instead of only listing them.
    #[arg(long)]
    pub yes: bool,

    /// The idempotency key of a retried call.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf repo handover`.
#[derive(Debug, Args)]
pub struct Handover {
    /// The registered project code.
    #[arg(value_name = "CODE")]
    pub code: ProjectCode,

    /// The instance to hand the repository to.
    #[arg(long = "to", value_name = "INSTANCE")]
    pub to: String,

    /// Claim a repository whose owner is not installed or whose owner
    /// record does not parse.
    #[arg(long)]
    pub force_orphan: bool,

    /// The idempotency key of a retried call.
    #[command(flatten)]
    pub retry: Retry,
}

/// Runs `eawf repo` and its verbs.
///
/// # Errors
///
/// Returns a usage error for a path that cannot be made absolute or an
/// unusable working directory or instance name, [`Failure::Exit`]
/// with the exit status of a refused or unanswered operation, and a defect
/// when the outcome cannot be printed.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Add(args) => {
            let params = RepoAddParams {
                idempotency_key: idempotency_key(invocation, args.retry.idempotency_key),
                path: absolute(args.path)?,
                workspace: None,
            };
            Hub::connect(invocation)?.finish("repo.add", &params, |answer, out| {
                let Answer::Repo(entry) = answer else {
                    return fallback(answer, out);
                };
                writeln!(
                    out,
                    "registered {} at {}",
                    entry.code,
                    entry.main_root.display()
                )
            })
        }
        Command::Move(args) => {
            let params = RepoMoveParams {
                idempotency_key: idempotency_key(invocation, args.retry.idempotency_key),
                code: args.code,
                path: absolute(args.path)?,
            };
            Hub::connect(invocation)?.finish("repo.move", &params, |answer, out| {
                let Answer::Repo(entry) = answer else {
                    return fallback(answer, out);
                };
                writeln!(out, "moved {} to {}", entry.code, entry.main_root.display())
            })
        }
        Command::Remove(args) => {
            let params = RepoCodeParams {
                idempotency_key: idempotency_key(invocation, args.retry.idempotency_key),
                code: args.code,
            };
            Hub::connect(invocation)?.finish("repo.remove", &params, |answer, out| {
                let Answer::RepoRemove(removed) = answer else {
                    return fallback(answer, out);
                };
                if removed.removed {
                    return writeln!(out, "removed {}", removed.code);
                }
                writeln!(out, "kept {}; it is blocked by:", removed.code)?;
                for blocker in &removed.blockers {
                    writeln!(out, "  {:?} {}", blocker.kind, blocker.key)?;
                }
                Ok(())
            })
        }
        Command::Prune(args) => {
            let params = RepoPruneParams {
                idempotency_key: idempotency_key(invocation, args.retry.idempotency_key),
                yes: args.yes,
            };
            Hub::connect(invocation)?.finish("repo.prune", &params, |answer, out| {
                let Answer::RepoPrune(pruned) = answer else {
                    return fallback(answer, out);
                };
                let codes = |codes: &[ProjectCode]| {
                    codes
                        .iter()
                        .map(ProjectCode::as_str)
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                if pruned.missing.is_empty() {
                    return writeln!(out, "no registered repository is missing");
                }
                writeln!(out, "missing: {}", codes(&pruned.missing))?;
                if pruned.removed.is_empty() {
                    writeln!(out, "run eawf repo prune --yes to remove them")
                } else {
                    writeln!(out, "removed: {}", codes(&pruned.removed))
                }
            })
        }
        Command::Handover(args) => {
            let params = RepoHandoverParams {
                idempotency_key: idempotency_key(invocation, args.retry.idempotency_key),
                code: args.code,
                to_instance: args.to,
                force_orphan: args.force_orphan,
            };
            Hub::connect(invocation)?.finish("repo.handover", &params, |answer, out| {
                let Answer::RepoHandover(handed) = answer else {
                    return fallback(answer, out);
                };
                if handed.from_instance == handed.to_instance {
                    writeln!(
                        out,
                        "{} is already owned by {}",
                        handed.code, handed.to_instance
                    )
                } else if handed.done {
                    writeln!(
                        out,
                        "handed {} from {} to {}",
                        handed.code, handed.from_instance, handed.to_instance
                    )
                } else {
                    writeln!(
                        out,
                        "{} stays with {}; run the hand-over again",
                        handed.code, handed.from_instance
                    )
                }
            })
        }
        Command::List => {
            let params = route_read(invocation, "repo.list", None)?;
            Hub::connect(invocation)?.finish("projection.read", &params, |answer, out| {
                let Answer::Projection(projection) = answer else {
                    return fallback(answer, out);
                };
                print_repo_rows(&projection.rows, out)
            })
        }
    }
}

/// Prints one line per registration: code, state, workspace and main
/// checkout, under a header.
fn print_repo_rows(rows: &[ProjectionRow], out: &mut dyn Write) -> io::Result<()> {
    if rows.is_empty() {
        return writeln!(out, "no repository is registered; run eawf init");
    }
    writeln!(
        out,
        "{:<16} {:<10} {:<16} MAIN CHECKOUT",
        "CODE", "STATE", "WORKSPACE"
    )?;
    for row in rows {
        writeln!(
            out,
            "{:<16} {:<10} {:<16} {}",
            row.key,
            row.status.value.as_deref().unwrap_or("unknown"),
            fact(row, "workspace"),
            fact(row, "main_root")
        )?;
    }
    Ok(())
}

/// Returns the fact `name` of `row`, or `-` when the row states none.
pub(super) fn fact<'a>(row: &'a ProjectionRow, name: &str) -> &'a str {
    row.facts.get(name).map_or("-", String::as_str)
}

/// Prints an answer of another type than the verb renders as its JSON.
pub(super) fn fallback(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let text = render_json(answer).map_err(io::Error::other)?;
    writeln!(out, "{text}")
}

/// Returns the `projection.read` request of `route` from the repository
/// home, for the entity `key` when given.
///
/// # Errors
///
/// Returns the failures of [`hub_call::repo_home`].
pub(super) fn route_read(
    invocation: &Invocation,
    route: &str,
    key: Option<String>,
) -> Result<RouteReadParams, Failure> {
    Ok(RouteReadParams {
        route: route.to_owned(),
        cwd: hub_call::repo_home(invocation)?,
        repo: None,
        key,
        filter: None,
        limit: None,
        window: None,
    })
}

/// Returns `path` made absolute against the working directory, as the hub
/// takes only absolute paths.
///
/// # Errors
///
/// Returns a usage error when the working directory cannot be read.
fn absolute(path: PathBuf) -> Result<PathBuf, Failure> {
    std::path::absolute(&path).map_err(|error| {
        UsageError {
            message: format!("cannot make {} absolute: {error}", path.display()),
            entity_ref: Some(path.display().to_string()),
            remediation: "pass an absolute path".to_owned(),
        }
        .into()
    })
}
