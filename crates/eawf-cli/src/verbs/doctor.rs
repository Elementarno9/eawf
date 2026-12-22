//! `eawf doctor`: run the doctor checks.

use std::fmt::Write as _;

use clap::Subcommand;
use eawf_layout::{Class, DiscoverError, Repo};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_store::doctor::{self, CheckReport, CheckStatus};
use serde::Serialize;

use super::{DEV5, Invocation, VERSION, not_built};
use crate::cli::{print_envelope, print_text};
use crate::hub_call;
use crate::usage::{Failure, UsageError};

/// Arguments of `eawf doctor`.
#[derive(Debug, clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Args {
    /// Run only the named check, such as seals.
    #[arg(long, value_name = "name")]
    pub check: Option<String>,
    /// A verb under `eawf doctor`.
    #[command(subcommand)]
    pub command: Option<Command>,
}

/// The verbs under `eawf doctor`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Check the hook subscriptions and the hook health rows.
    Hooks,
}

/// Every check of the Doctor table, in its order; the store integrity row
/// is the four checks of the store and the evidence digest check.
const CHECKS: [&str; 17] = [
    HUB_SUPERVISION,
    "plugin.version",
    "hooks",
    "claude.statusline",
    "rules.budget",
    "memory.writers",
    "config",
    "registry",
    doctor::SEALS,
    doctor::LOG_CHAIN,
    doctor::BACKUP,
    doctor::KEY_COLLISION,
    "evidence-digest",
    "branch.currency",
    "worktrees",
    "leftovers",
    "disk-use",
];

/// The hub check: of its rows this build runs only whether the hub runs
/// the build installed at its executable's path.
const HUB_SUPERVISION: &str = "hub.supervision";

/// The checks that read the repository's store.
const STORE_CHECKS: [&str; 4] = [
    doctor::SEALS,
    doctor::LOG_CHAIN,
    doctor::BACKUP,
    doctor::KEY_COLLISION,
];

/// The result `eawf doctor --json` prints.
#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct DoctorResult {
    /// One report per check run, in table order.
    checks: Vec<CheckReport>,
}

/// Runs `eawf doctor` and the verbs under it.
///
/// # Errors
///
/// Returns a usage error for a `--check` name outside the Doctor table
/// and for a verb whose handler this build does not hold, naming the
/// release planned to build it. When a store check runs, prints the
/// refusal of a directory in no eawf repository (`repo_not_registered`,
/// exit 1) and of an eawf 0.6 or 0.7 tree (`store_upgrade_required`,
/// exit 6). Returns [`Failure::Exit`] with status 1 when a check fails,
/// after printing the checks, or with `--json` a refusal naming each
/// failed check; a warning leaves the status 0. Returns a defect when the
/// result does not serialize.
pub fn handle(args: Args, invocation: &Invocation) -> Result<(), Failure> {
    match args.command {
        Some(Command::Hooks) => Err(not_built(invocation, DEV5).into()),
        None => run(args.check.as_deref(), invocation),
    }
}

/// Reports whether the hub runs the build now installed at its
/// executable's path: a warning naming the path and the fix when it runs
/// an older one. The supervisor unit rows are not built, so a hub that
/// does not answer is skipped as not running.
///
/// # Errors
///
/// Returns the usage error of an instance name that does not parse and
/// the defect of an unknown home folder.
fn hub_supervision(invocation: &Invocation) -> Result<CheckReport, Failure> {
    let (status, message) = match hub_call::try_connect(invocation)? {
        Ok(hub) => match hub.older_build() {
            Some(path) => (
                CheckStatus::Warn,
                format!(
                    "degraded: the hub runs an older build of {}; {}",
                    path.display(),
                    hub_call::OLDER_BUILD_FIX
                ),
            ),
            None => (
                CheckStatus::Pass,
                "the hub answers and runs the installed build".to_owned(),
            ),
        },
        // The supervisor unit rows that would tell why are not built.
        Err(_) => (CheckStatus::Skip, "the hub is not running".to_owned()),
    };
    Ok(CheckReport {
        name: HUB_SUPERVISION.to_owned(),
        status,
        message,
        remediation: None,
    })
}

/// Runs every check, or only `selected`, prints the reports and fails
/// when one check fails.
fn run(selected: Option<&str>, invocation: &Invocation) -> Result<(), Failure> {
    let names: Vec<&str> = match selected {
        None => CHECKS.to_vec(),
        Some(name) if CHECKS.contains(&name) => vec![name],
        Some(name) => {
            return Err(UsageError {
                message: format!("unknown doctor check: {name}"),
                entity_ref: Some(name.to_owned()),
                remediation: format!("valid values: {}", CHECKS.join(", ")),
            }
            .into());
        }
    };
    let store = names.iter().any(|name| STORE_CHECKS.contains(name));
    let repo = if store { Some(repo(invocation)?) } else { None };
    let checks = names
        .into_iter()
        .map(|name| {
            Ok(match (name, &repo) {
                (HUB_SUPERVISION, _) => hub_supervision(invocation)?,
                (doctor::SEALS, Some(repo)) => doctor::seals(repo),
                (doctor::LOG_CHAIN, Some(repo)) => doctor::log_chain(repo),
                (doctor::BACKUP, Some(repo)) => doctor::backup(repo),
                (doctor::KEY_COLLISION, Some(repo)) => doctor::key_collision(repo),
                _ => CheckReport {
                    name: name.to_owned(),
                    status: CheckStatus::Skip,
                    message: format!("not built in {VERSION}"),
                    remediation: None,
                },
            })
        })
        .collect::<Result<Vec<CheckReport>, Failure>>()?;
    let failed: Vec<&CheckReport> = checks
        .iter()
        .filter(|check| check.status == CheckStatus::Fail)
        .collect();
    if invocation.json {
        if !failed.is_empty() {
            return Err(hub_call::refuse_exit(
                invocation,
                ExitCode::UserError,
                &failure_message(&failed),
            ));
        }
        print_envelope(&invocation.verb, DoctorResult { checks })?;
        return Ok(());
    }
    print_text(&render(&checks));
    if failed.is_empty() {
        Ok(())
    } else {
        Err(Failure::Exit(ExitCode::UserError))
    }
}

/// Names each failed check with its message and its next step, such as
/// `doctor check seals failed: <message> (hint: <next step>)`, joined by
/// `; `.
fn failure_message(failed: &[&CheckReport]) -> String {
    failed
        .iter()
        .map(|check| {
            let hint = check
                .remediation
                .as_ref()
                .map_or_else(String::new, |remediation| format!(" (hint: {remediation})"));
            format!(
                "doctor check {} failed: {}{hint}",
                check.name, check.message
            )
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Finds the managed repository the store checks read, in the order of
/// [`hub_call::discover`]: `EAWF_ROOT`, then `-w`, then the working
/// directory. The configuration files are not loaded, so doctor still
/// runs where one of them does not load.
fn repo(invocation: &Invocation) -> Result<Repo, Failure> {
    let repo = hub_call::discover(invocation).map_err(|error| {
        let remediation = match &error {
            DiscoverError::NotManaged { .. } => "run eawf init",
            DiscoverError::LinkedWorktree { .. }
            | DiscoverError::Bare
            | DiscoverError::Git { .. } => "",
        };
        hub_call::refuse(
            invocation,
            vec![hub_call::refusal(
                ErrorCode::RepoNotRegistered,
                error.to_string(),
                None,
                remediation,
            )],
        )
    })?;
    if repo.class != Class::Managed {
        return Err(hub_call::refuse(
            invocation,
            vec![hub_call::refusal(
                ErrorCode::StoreUpgradeRequired,
                format!("{} holds an eawf 0.6 or 0.7 tree", repo.main_root.display()),
                None,
                "run eawf import",
            )],
        ));
    }
    Ok(repo)
}

/// Renders one line per check, `<status> <name>: <message>`, and the next
/// step under a failed one.
fn render(checks: &[CheckReport]) -> String {
    let mut text = String::new();
    for check in checks {
        let status = match check.status {
            CheckStatus::Pass => "pass",
            CheckStatus::Fail => "fail",
            CheckStatus::Warn => "warn",
            CheckStatus::Skip => "skip",
        };
        // Writing to a String cannot fail.
        let _ = writeln!(text, "{status} {}: {}", check.name, check.message);
        if let Some(remediation) = &check.remediation {
            let _ = writeln!(text, "  hint: {remediation}");
        }
    }
    text
}
