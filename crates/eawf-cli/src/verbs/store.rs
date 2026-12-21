//! `eawf store`: upgrade the store format and redact stored content.

use clap::{Args, Subcommand};
use eawf_cli::decode::Answer;
use eawf_model::keys::ProjectCode;
use eawf_model::repo_ops::RepoCodeParams;
use eawf_store::format::UpgradeOutcome;

use super::{DEV4, Invocation, not_built};
use crate::hub_call::{self, Hub, Retry};
use crate::usage::{Failure, UsageError};

/// The verbs of `eawf store`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Upgrade the store to this release's format.
    Upgrade(Upgrade),
    /// Redact stored content.
    RedactContent,
}

/// Arguments of `eawf store upgrade`.
#[derive(Debug, Args)]
pub struct Upgrade {
    /// The project code of the registered repository, such as ABC.
    #[arg(value_name = "CODE")]
    pub code: String,

    /// The idempotency key of the upgrade.
    #[command(flatten)]
    pub retry: Retry,
}

/// Runs `eawf store` and its verbs.
///
/// # Errors
///
/// Returns a usage error for a code that is not a project code and for a
/// verb whose handler this build does not hold, naming the release planned
/// to build it, and [`Failure::Exit`] with the status of a failure already
/// printed.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Upgrade(Upgrade { code, retry }) => upgrade(&code, retry, invocation),
        Command::RedactContent => Err(not_built(invocation, DEV4).into()),
    }
}

/// `store upgrade`: asks the hub to bring the repository's store to the
/// format this release writes and prints what it did, such as `ABC is at
/// format 2; nothing to upgrade`.
fn upgrade(code: &str, retry: Retry, invocation: &Invocation) -> Result<(), Failure> {
    let code: ProjectCode = code.parse().map_err(|error: eawf_model::keys::KeyError| {
        Failure::Usage(UsageError {
            message: format!("{code:?} is not a project code: {error}"),
            entity_ref: Some(code.to_owned()),
            remediation: "run eawf repo list".to_owned(),
        })
    })?;
    let request = RepoCodeParams {
        idempotency_key: hub_call::idempotency_key(invocation, retry.idempotency_key),
        code,
    };
    Hub::connect(invocation)?.finish("store.upgrade", &request, |answer, out| {
        let Answer::StoreUpgrade(answer) = answer else {
            return Ok(());
        };
        let outcome = if answer.from_format == answer.to_format {
            UpgradeOutcome::Current {
                project: answer.code.clone(),
                format: answer.to_format,
            }
        } else {
            UpgradeOutcome::Upgraded {
                project: answer.code.clone(),
                from: answer.from_format,
                to: answer.to_format,
            }
        };
        writeln!(out, "{outcome}")
    })
}
