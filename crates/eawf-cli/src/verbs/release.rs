//! `eawf release`: release a version, or show and list releases.

#![expect(
    dead_code,
    reason = "the release handler that reads its version is not built yet"
)]

use std::io::{self, Write};

use clap::Subcommand;
use eawf_cli::decode::Answer;
use eawf_model::entity_read::EntityGroup;
use eawf_model::release::ReleaseShowParams;
use eawf_model::seal::Version;

use super::{DEV5, Invocation, not_built};
use crate::hub_call::{self, Hub};
use crate::usage::{Failure, UsageError};

/// Arguments of `eawf release`. A word that names a subcommand is the
/// subcommand, so `eawf release show` never releases a version `show`.
#[derive(Debug, clap::Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct Args {
    /// The version to release, such as 0.1.0.
    #[arg(value_name = "version", required = true)]
    pub version: Option<String>,
    /// A verb under `eawf release`.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// The verbs under `eawf release`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print one release.
    Show(Show),
    /// List the releases.
    List,
}

/// Arguments of `eawf release show`.
#[derive(Debug, clap::Args)]
pub struct Show {
    /// The release's version.
    #[arg(value_name = "VERSION")]
    pub version: String,
}

/// Runs `eawf release` and the verbs under it: `show` sends
/// `release.show`, `list` sends `entity.list`.
///
/// # Errors
///
/// Returns the usage error of a malformed version, the failures of the
/// hub call, and the usage error of `eawf release <version>`, which this
/// build does not hold.
pub fn handle(args: Args, invocation: &Invocation) -> Result<(), Failure> {
    match args.command {
        None => Err(not_built(invocation, DEV5).into()),
        Some(Command::List) => hub_call::list(invocation, EntityGroup::Release),
        Some(Command::Show(show)) => {
            let version: Version = show.version.parse().map_err(|_| UsageError {
                message: format!("{} is not a version", show.version),
                entity_ref: Some(show.version.clone()),
                remediation: "list the versions with eawf release list".to_owned(),
            })?;
            let repo = hub_call::repository(invocation)?;
            let params = ReleaseShowParams {
                cwd: repo.main_root,
                version: Some(version),
            };
            Hub::connect(invocation)?.finish("release.show", &params, text)
        }
    }
}

/// Renders a release: its version, tag and commit, then each target.
fn text(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let Answer::Release(view) = answer else {
        return writeln!(out, "{}", serde_json::to_string(answer).unwrap_or_default());
    };
    let release = &view.release;
    writeln!(out, "{}  {}  {}", release.version, release.tag, release.sha)?;
    for target in &view.targets {
        let status = serde_json::to_value(target.status).map_err(io::Error::other)?;
        writeln!(
            out,
            "  {}: {}",
            target.name,
            status.as_str().unwrap_or_default()
        )?;
    }
    Ok(())
}
