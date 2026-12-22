//! `eawf worktree`: create, list, land, adopt, resolve and reap worktrees.

#![expect(
    dead_code,
    reason = "the handlers that read these arguments are not built yet"
)]

use std::path::PathBuf;

use clap::{Args, Subcommand};

use super::{DEV5, Invocation, not_built};
use crate::usage::Failure;

/// The verbs of `eawf worktree`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create a worktree for a Task, or a scratch worktree.
    Create(Create),
    /// List the worktrees.
    List(List),
    /// Land a Task worktree's commits.
    Land(Land),
    /// Adopt a worktree eawf did not create.
    Adopt(Adopt),
    /// Archive or keep a leftover worktree.
    Resolve(Resolve),
    /// Reap the worktrees whose work has landed.
    Gc(Gc),
}

/// Arguments of `eawf worktree create`.
#[derive(Debug, Args)]
pub struct Create {
    /// The Task the worktree is for.
    #[arg(value_name = "TASK")]
    pub task: Option<String>,

    /// The commit or branch to start from.
    #[arg(long, value_name = "REF")]
    pub from: Option<String>,

    /// Create a scratch worktree with this name.
    #[arg(long, value_name = "name")]
    pub scratch: Option<String>,

    /// How long a scratch worktree lives, in hours (12h) or days (3d).
    #[arg(long, value_name = "TTL")]
    pub ttl: Option<String>,
}

/// Arguments of `eawf worktree list`.
#[derive(Debug, Args)]
pub struct List {
    /// List the worktrees of every repository.
    #[arg(long)]
    pub all: bool,
}

/// Arguments of `eawf worktree land`.
#[derive(Debug, Args)]
pub struct Land {
    /// The Task whose worktree lands.
    #[arg(value_name = "TASK")]
    pub task: String,
}

/// Arguments of `eawf worktree adopt`.
#[derive(Debug, Args)]
pub struct Adopt {
    /// The worktree's folder.
    #[arg(value_name = "path")]
    pub path: PathBuf,

    /// The Task the worktree serves.
    #[arg(long, value_name = "TASK")]
    pub task: Option<String>,

    /// Adopt it as a scratch worktree.
    #[arg(long)]
    pub scratch: bool,
}

/// Arguments of `eawf worktree resolve`.
#[derive(Debug, Args)]
pub struct Resolve {
    /// The worktree's name.
    #[arg(value_name = "name")]
    pub name: String,

    /// Archive the worktree and remove its folder.
    #[arg(long)]
    pub archive: bool,

    /// Keep the worktree.
    #[arg(long)]
    pub keep: bool,

    /// Keep it until this day, as YYYY-MM-DD.
    #[arg(long, value_name = "DATE")]
    pub until: Option<String>,
}

/// Arguments of `eawf worktree gc`.
#[derive(Debug, Args)]
pub struct Gc {
    /// Print what would be reaped and change nothing.
    #[arg(long)]
    pub dry_run: bool,
}

/// Runs `eawf worktree` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, naming the release planned to build it.
pub fn handle(_command: Command, invocation: &Invocation) -> Result<(), Failure> {
    Err(not_built(invocation, DEV5).into())
}
