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
    /// Repair what a check finds where it can, such as a folder access
    /// list wider than the owner's on Windows.
    #[arg(long)]
    pub fix: bool,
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
/// is the four checks of the store and the evidence digest check, and the
/// folder permissions check closes the table.
const CHECKS: [&str; 18] = [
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
    MODES,
];

/// The folder permissions check; of its rows this build runs the access
/// lists on Windows.
const MODES: &str = "modes";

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
/// result does not serialize, and on Windows when the current user's SID
/// cannot be read for the `modes` check.
pub fn handle(args: Args, invocation: &Invocation) -> Result<(), Failure> {
    match args.command {
        Some(Command::Hooks) => Err(not_built(invocation, DEV5).into()),
        None => run(args.check.as_deref(), args.fix, invocation),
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

/// Runs every check, or only `selected`, repairing what it finds where it
/// can when `fix` is set, prints the reports and fails when one check
/// fails.
fn run(selected: Option<&str>, fix: bool, invocation: &Invocation) -> Result<(), Failure> {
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
    let store = names
        .iter()
        .any(|name| STORE_CHECKS.contains(name) || (cfg!(windows) && *name == MODES));
    let repo = if store { Some(repo(invocation)?) } else { None };
    // No check of this system's build repairs anything yet.
    #[cfg(not(windows))]
    let _ = fix;
    let checks = names
        .into_iter()
        .map(|name| {
            Ok(match (name, &repo) {
                (HUB_SUPERVISION, _) => hub_supervision(invocation)?,
                #[cfg(windows)]
                (MODES, Some(repo)) => modes::check(repo, fix, invocation)?,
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

/// The `modes` check on Windows: the access list of each folder that holds
/// one user's data is the owner-only one.
#[cfg(windows)]
mod modes {
    use std::fs;
    use std::path::{Path, PathBuf};

    use eawf_layout::{CacheFile, Repo, RuntimeKind, UserRoots};
    use eawf_platform::acl::{self, Folder};
    use eawf_platform::windows::acl as dacl;
    use eawf_store::doctor::{CheckReport, CheckStatus};

    use super::{Invocation, MODES};
    use crate::hub_call;
    use crate::usage::Failure;

    /// Compares the access list of every folder in scope with the
    /// owner-only plan: each folder from the repository's `runtime/` and
    /// `cache/` down, and the instance's configuration root, hub home and
    /// cache root where they exist. Each of these roots must hold the plan
    /// protected; a folder below `runtime/` or `cache/` passes when it
    /// takes the plan from its parent. A wider or unprotected root, or a
    /// folder below with an entry of its own beyond the plan, is a warning
    /// naming the folder; with `fix` the list is rewritten instead, a
    /// folder below to inherit from its parent, and only a folder that
    /// cannot be rewritten warns. No Run folder is in scope yet.
    ///
    /// The `cache/` folder is created when missing, as every reader of the
    /// repository's cache does.
    ///
    /// # Errors
    ///
    /// Returns the usage error of an instance name that does not parse, and
    /// a defect when the home folder is unknown, the current user's SID
    /// cannot be read or `cache/` cannot be created.
    pub(super) fn check(
        repo: &Repo,
        fix: bool,
        invocation: &Invocation,
    ) -> Result<CheckReport, Failure> {
        let (_, roots) = hub_call::instance(invocation)?;
        let owner = eawf_platform::sid::current_user_sid()
            .map_err(|error| Failure::Defect(format!("cannot read the user's SID: {error}")))?;
        let (folders, mut problems) = folders(repo, &roots)?;
        let mut fixed = 0_usize;
        for (folder, kind) in &folders {
            let (repair, found) = match dacl::read(folder) {
                Ok(current) => {
                    let findings = acl::classify(&current, &owner, *kind);
                    if findings.is_empty() {
                        continue;
                    }
                    let found = findings
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    (acl::fix_plan(&current, &owner, *kind), found)
                }
                Err(error) => {
                    let unknown = acl::Dacl {
                        protected: false,
                        entries: Vec::new(),
                    };
                    (
                        acl::fix_plan(&unknown, &owner, *kind),
                        format!("cannot read its access list: {error}"),
                    )
                }
            };
            if !fix {
                problems.push(format!("{} {found}", folder.display()));
                continue;
            }
            match dacl::apply(folder, &repair) {
                Ok(()) => fixed += 1,
                Err(error) => problems.push(format!(
                    "{} cannot take the owner-only access list: {error}",
                    folder.display()
                )),
            }
        }
        let (status, message, remediation) = match (problems.is_empty(), fixed) {
            (true, 0) => (
                CheckStatus::Pass,
                format!(
                    "each of {} folders holds the owner-only access list",
                    folders.len()
                ),
                None,
            ),
            (true, fixed) => (
                CheckStatus::Pass,
                format!("rewrote the access list of {fixed} folders to the owner-only one"),
                None,
            ),
            (false, _) => (
                CheckStatus::Warn,
                problems.join("; "),
                (!fix).then(|| "run eawf doctor --fix".to_owned()),
            ),
        };
        Ok(CheckReport {
            name: MODES.to_owned(),
            status,
            message,
            remediation,
        })
    }

    /// The folders in scope, each with what it must hold.
    type Folders = Vec<(PathBuf, Folder)>;

    /// Lists the folders in scope that exist, parents before children, and
    /// a problem line for each folder below `runtime/` or `cache/` that
    /// cannot be listed.
    fn folders(repo: &Repo, roots: &UserRoots) -> Result<(Folders, Vec<String>), Failure> {
        let runtime = repo.runtime_path(RuntimeKind::Log);
        let cache = repo
            .cache_file(CacheFile::Index)
            .map_err(|error| Failure::Defect(format!("cannot create the cache folder: {error}")))?;
        let mut folders = Vec::new();
        let mut problems = Vec::new();
        for tree in [runtime.parent(), cache.parent()].into_iter().flatten() {
            if is_folder(tree) {
                walk(tree, &mut folders, &mut problems);
            }
        }
        for root in [&roots.config, &roots.hub_home, &roots.cache] {
            if is_folder(root) {
                folders.push((root.clone(), Folder::Private));
            }
        }
        Ok((folders, problems))
    }

    /// Adds the root `top` and every folder below it, in name order, to
    /// `folders`, without following links or junctions.
    fn walk(top: &Path, folders: &mut Folders, problems: &mut Vec<String>) {
        let mut pending = vec![(top.to_path_buf(), Folder::Private)];
        while let Some((folder, kind)) = pending.pop() {
            let mut children = match child_folders(&folder) {
                Ok(children) => children,
                Err(error) => {
                    problems.push(format!("{} cannot be listed: {error}", folder.display()));
                    Vec::new()
                }
            };
            folders.push((folder, kind));
            children.sort();
            pending.extend(
                children
                    .into_iter()
                    .rev()
                    .map(|child| (child, Folder::Below)),
            );
        }
    }

    fn child_folders(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
        let mut children = Vec::new();
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                children.push(entry.path());
            }
        }
        Ok(children)
    }

    /// Whether `path` is a folder itself rather than a link to one.
    fn is_folder(path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
    }
}
