//! `eawf import`: import an eawf 0.7 repository, its configuration files or
//! the 0.7 registry.
//!
//! A local verb: the importer of eawf-store runs in this process and no
//! operation imports anything. The one hub traffic is around a repository
//! import: a repository the selected instance has registered is released
//! with `repo.remove` first, because the importer is the state writer while
//! it runs, and claimed again with `repo.add` afterwards.

use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_layout::{Class, CommittedWriter, DiscoverError, Env, Instance, Repo, User, UserRoots};
use eawf_model::error::ErrorCode;
use eawf_model::repo_ops::{RepoAddParams, RepoCodeParams};
use eawf_model::seal::UtcTimestamp;
use eawf_store::import::config::{
    Action as ConfigAction, ConfigImport, REPORT_FILE, ReportRow, import_config,
};
use eawf_store::import::legacy::read_tree;
use eawf_store::import::receipt::{Mode, Receipt};
use eawf_store::import::registry::{self, import_registry};
use eawf_store::import::run::{Action, ActionKind};
use eawf_store::import::{ImportError, Options, Outcome, run};
use eawf_store::registry::{Registry, RegistryError};
use serde_json::json;

use super::{DEV5, DEV6, Invocation, VERSION, word_not_built};
use crate::cli::{print_envelope, print_text};
use crate::hub_call::{self, Hub, refusal, refuse};
use crate::usage::{Failure, UsageError};

/// The registry file in a hub home.
const REGISTRY_FILE: &str = "registry.json";

/// The command line the importer leaves the staged result to.
const COMMIT_HINT: &str = "git commit -m \"state: import the 0.7 tree\"";

/// Arguments of `eawf import`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The eawf 0.7 clone to import.
    #[arg(long, value_name = "CLONE")]
    pub from: Option<PathBuf>,

    /// Import this repository's 0.7 tree as a read-only shadow.
    #[arg(long)]
    pub shadow: bool,

    /// Import an export bundle.
    #[arg(
        long,
        value_name = "BUNDLE",
        conflicts_with_all = ["from", "shadow", "repo", "registry", "config_only"]
    )]
    pub bundle: Option<PathBuf>,

    /// The repository to import into.
    #[arg(long, value_name = "REPO")]
    pub repo: Option<PathBuf>,

    /// Import the 0.7 workspace registry.
    #[arg(long, conflicts_with_all = ["from", "shadow", "repo", "config_only"])]
    pub registry: bool,

    /// Convert only the 0.7 configuration files of the repository and the
    /// user.
    #[arg(long, conflicts_with_all = ["from", "shadow"])]
    pub config_only: bool,

    /// Print what would be imported and write nothing.
    #[arg(long)]
    pub dry_run: bool,

    /// Import while an eawf plugin older than 0.7.4 is installed.
    #[arg(long)]
    pub allow_old_clients: bool,
}

/// Runs `eawf import`.
///
/// # Errors
///
/// Returns a usage error, exit 1, for `--bundle` and
/// `--allow-old-clients`, which this build does not run, for an instance name that is not one, and for the importer's
/// own usage errors; [`Failure::Exit`] after printing any other refusal
/// with its code's exit: `linked_worktree` 2, `hub_running` 4, a failed
/// step 5; and a defect when no home folder is known or a result does not
/// serialize.
pub fn handle(args: Args, invocation: &Invocation) -> Result<(), Failure> {
    if args.bundle.is_some() {
        return Err(UsageError {
            message: "eawf import --bundle has no handler in this build".to_owned(),
            entity_ref: Some("--bundle".to_owned()),
            remediation: format!("not built in {VERSION}; planned for {DEV6}"),
        }
        .into());
    }
    if args.allow_old_clients {
        return Err(word_not_built(invocation, "--allow-old-clients", DEV5).into());
    }
    let user = User::host().map_err(|error| Failure::Defect(error.to_string()))?;
    let (name, roots) = hub_call::instance(invocation)?;
    if args.registry {
        return import_the_registry(invocation, &user, &roots, args.dry_run);
    }
    let cwd = std::env::current_dir().map_err(|error| Failure::Defect(error.to_string()))?;
    // `--repo`, else the repository home. The importer finds the main
    // checkout itself, so a linked worktree is refused with its own code.
    let repo = match &args.repo {
        Some(repo) => cwd.join(repo),
        None => hub_call::repo_home(invocation)?,
    };
    if args.config_only {
        return import_the_configuration(invocation, &user, &roots, &repo, args.dry_run);
    }
    let options = Options {
        repo,
        from: args.from.map(|from| cwd.join(from)),
        shadow: args.shadow,
        dry_run: args.dry_run,
        allow_old_clients: false,
        hub_home: roots.hub_home.clone(),
        // `hub_call::instance` has checked the name already.
        instance: Instance::parse(&name).map_err(|error| Failure::Defect(error.to_string()))?,
    };
    // A shadow import writes no repository and a dry run nothing, so only
    // a repository import needs the repository's hub to let go of it.
    let released = if options.shadow || options.dry_run {
        None
    } else {
        release(invocation, &roots, &options)?
    };
    let printed = match run(&options) {
        Ok(outcome) => print_outcome(&outcome, &options.hub_home, invocation.json),
        Err(error) => Err(import_refusal(invocation, &error)),
    };
    let claimed = released.map(|released| claim(invocation, released));
    match (printed, claimed) {
        (Err(failure), _) | (Ok(()), Some(Err(failure))) => Err(failure),
        (Ok(()), None | Some(Ok(()))) => Ok(()),
    }
}

/// A repository released from its hub for the import.
struct Released {
    main_root: PathBuf,
    workspace: Option<String>,
}

/// Releases the repository `options` names from the selected instance's
/// hub when that instance has it registered and its hub runs. A repository
/// no running hub holds is left to the importer's step 0, which names what
/// is bound and how to release it.
fn release(
    invocation: &Invocation,
    roots: &UserRoots,
    options: &Options,
) -> Result<Option<Released>, Failure> {
    let Ok(found) = Repo::discover(&options.repo, &Env::default()) else {
        return Ok(None);
    };
    // A managed repository with no tree to merge has nothing to import, so
    // its hub keeps it.
    if found.class == Class::Managed && options.from.is_none() {
        return Ok(None);
    }
    let Ok(registry) = Registry::read(&roots.hub_home.join(REGISTRY_FILE)) else {
        return Ok(None);
    };
    let main_root = canonical(&found.main_root);
    let Some(entry) = registry
        .repos
        .values()
        .find(|entry| canonical(&entry.main_root) == main_root)
    else {
        return Ok(None);
    };
    if !matches!(hub_lock(roots)?, HubLock::Running) {
        return Ok(None);
    }
    let params = RepoCodeParams {
        idempotency_key: hub_call::idempotency_key(invocation, None),
        code: entry.code.clone(),
    };
    Hub::connect(invocation)?.ask("repo.remove", &params)?;
    Ok(Some(Released {
        main_root: found.main_root,
        workspace: entry
            .workspace
            .as_ref()
            .map(|workspace| workspace.as_str().to_owned()),
    }))
}

/// Claims `released` again for the selected instance, whatever the import
/// did, so the repository is not left without an owner; a failed import is
/// rerun after a release of its own.
fn claim(invocation: &Invocation, released: Released) -> Result<(), Failure> {
    let params = RepoAddParams {
        idempotency_key: hub_call::idempotency_key(invocation, None),
        path: released.main_root,
        workspace: released.workspace,
    };
    Hub::connect(invocation)?.ask("repo.add", &params)?;
    Ok(())
}

/// Returns `path` resolved through links, without the Windows verbatim
/// prefix, as the registry stores a main checkout; `path` itself when it
/// cannot be resolved.
fn canonical(path: &Path) -> PathBuf {
    fs::canonicalize(path).map_or_else(|_| path.to_path_buf(), Repo::without_verbatim_prefix)
}

/// Prints what an import did: `already migrated`, one row per planned
/// action, or the receipt element's summary with the next step.
fn print_outcome(outcome: &Outcome, hub_home: &Path, json: bool) -> Result<(), Failure> {
    if json {
        let result = match outcome {
            Outcome::AlreadyMigrated => json!({"outcome": "already_migrated"}),
            Outcome::Planned(actions) => json!({"outcome": "planned", "actions": actions}),
            Outcome::Imported(receipt) => json!({"outcome": "imported", "receipt": receipt}),
        };
        return print_envelope("import", result);
    }
    let text = match outcome {
        Outcome::AlreadyMigrated => "already migrated\n".to_owned(),
        Outcome::Planned(actions) => actions.iter().map(action_row).collect(),
        Outcome::Imported(receipt) => summary(receipt, hub_home),
    };
    print_text(&text);
    Ok(())
}

/// One dry-run row: step, action, from, to and bytes, tab-separated; a
/// lease adds its branch and its uncommitted entries.
fn action_row(action: &Action) -> String {
    let kind = match action.action {
        ActionKind::Write => "write",
        ActionKind::Append => "append",
        ActionKind::Move => "move",
        ActionKind::Remove => "remove",
        ActionKind::Prune => "prune",
    };
    let step = serde_json::to_value(action.step)
        .ok()
        .and_then(|step| step.as_str().map(str::to_owned))
        .unwrap_or_default();
    let lease = action.lease.as_ref().map_or_else(String::new, |lease| {
        format!(
            "\tbranch {}\t{} uncommitted",
            lease.branch.as_deref().unwrap_or("(detached)"),
            lease.uncommitted
        )
    });
    format!(
        "{step}\t{kind}\t{}\t{}\t{}{lease}\n",
        action.from, action.to, action.bytes
    )
}

/// The text summary of one import's receipt element: its counts, one row
/// per value the converter shortened, and the next step.
fn summary(receipt: &Receipt, hub_home: &Path) -> String {
    let mode = match receipt.mode {
        Mode::Convert => "converted",
        Mode::Merge => "merged",
        Mode::Shadow => "shadow",
    };
    let mut text = format!(
        "imported {} ({mode}): {} source files read, {} paths staged\n",
        receipt.import,
        receipt.sources.len(),
        receipt.staged.len()
    );
    for transform in &receipt.transforms {
        text.push_str(&format!(
            "shortened {} {} from {} characters: {}\n",
            transform.key, transform.field, transform.original_length, transform.reason
        ));
    }
    match receipt.mode {
        Mode::Shadow => text.push_str(&format!(
            "the shadow folder is under {}\n",
            hub_home.join("shadow").display()
        )),
        Mode::Convert | Mode::Merge => {
            text.push_str(&format!("commit the staged paths with: {COMMIT_HINT}\n"));
        }
    }
    text
}

/// Prints an import refusal and returns the failure to exit with. A usage
/// error goes out as one, exit 1; a leak-gate refusal carries
/// `import_leak_refused`, exit 2, with every finding in its one message;
/// an old plugin carries `old_client`, exit 2, with how to update it;
/// any other refusal carries its code and that code's exit, and a step
/// that failed without a code exits 5 with the cause alone.
fn import_refusal(invocation: &Invocation, error: &ImportError) -> Failure {
    if let ImportError::Usage(message) = error {
        return UsageError {
            message: message.clone(),
            entity_ref: None,
            remediation: "see eawf import --help".to_owned(),
        }
        .into();
    }
    if matches!(error, ImportError::Leak { .. }) {
        return refuse(
            invocation,
            vec![refusal(
                ErrorCode::ImportLeakRefused,
                error.to_string(),
                None,
                "remove the personal data from the named lines, then run eawf import again",
            )],
        );
    }
    // The importer's own text names the override flag, which this build
    // refuses, so the refusal is worded here.
    if let ImportError::OldClient { version, dir } = error {
        return refuse(
            invocation,
            vec![refusal(
                ErrorCode::OldClient,
                format!(
                    "old_client: eawf plugin {version} is installed in {}",
                    dir.display()
                ),
                None,
                "update the eawf plugin to 0.7.4 or remove it, then run eawf import again",
            )],
        );
    }
    codeless_or(
        invocation,
        error.code(),
        &error.to_string(),
        None,
        "fix the cause above, then run eawf import again",
    )
}

/// Prints `message` as the refusal of `code` with `remediation` and
/// returns the failure that exits with that code's exit. A failure with
/// no code, which the closed code set cannot carry in `errors[]`, is
/// returned as a defect, so it exits 5 with its cause as the `error:`
/// line in text mode and as the envelope's `message` with `--json`.
fn codeless_or(
    invocation: &Invocation,
    code: Option<ErrorCode>,
    message: &str,
    entity_ref: Option<String>,
    remediation: &str,
) -> Failure {
    match code {
        Some(code) => refuse(
            invocation,
            vec![refusal(code, message.to_owned(), entity_ref, remediation)],
        ),
        None => Failure::Defect(message.to_owned()),
    }
}

/// `eawf import --config-only`: converts the 0.7 configuration files of the
/// repository at `repo` and of the user. A dry run converts them into a
/// scratch folder of the hub home holding copies of the targets that
/// exist, so it reports what the real run would, and deletes the folder.
fn import_the_configuration(
    invocation: &Invocation,
    user: &User,
    roots: &UserRoots,
    repo: &Path,
    dry_run: bool,
) -> Result<(), Failure> {
    let found = match Repo::discover(repo, &Env::default()) {
        Ok(found) if found.class == Class::Legacy07 => found,
        Ok(found) => {
            return Err(config_needs_legacy(repo, &format!("{:?}", found.class)));
        }
        Err(DiscoverError::NotManaged { .. }) => {
            return Err(config_needs_legacy(repo, "NotManaged"));
        }
        Err(error) => {
            return Err(UsageError {
                message: error.to_string(),
                entity_ref: Some(repo.display().to_string()),
                remediation: "name the main checkout of a 0.7 tree with --repo".to_owned(),
            }
            .into());
        }
    };
    let tree = read_tree(&found).map_err(|error| import_refusal(invocation, &error.into()))?;
    let user_source = user.home.join(".config").join("eawf").join("config.yaml");
    let user_output = roots.config.join("config.toml");
    let rows = if dry_run {
        let scratch = roots
            .hub_home
            .join("scratch")
            .join(format!("dry-run-config-{}", tree.project.code));
        let output = Repo {
            main_root: scratch.clone(),
            class: Class::Managed,
        };
        let scratch_user = scratch.join("user-config.toml");
        prepare_scratch(&scratch, &found, &user_output, &scratch_user)
            .map_err(|error| Failure::Defect(format!("{}: {error}", scratch.display())))?;
        let rows = import_config(&ConfigImport {
            source: &found.main_root,
            output: &output,
            user_source: &user_source,
            user_output: &scratch_user,
            project: &tree.project,
            writer: &CommittedWriter::import(),
        });
        fs::remove_dir_all(&scratch)
            .map_err(|error| Failure::Defect(format!("{}: {error}", scratch.display())))?;
        rows
    } else {
        import_config(&ConfigImport {
            source: &found.main_root,
            output: &found,
            user_source: &user_source,
            user_output: &user_output,
            project: &tree.project,
            writer: &CommittedWriter::import(),
        })
    }
    .map_err(|error| import_refusal(invocation, &error.into()))?;
    if invocation.json {
        return print_envelope("import", json!({"outcome": "config", "rows": rows}));
    }
    print_text(&rows.iter().map(config_row).collect::<String>());
    Ok(())
}

fn config_needs_legacy(repo: &Path, class: &str) -> Failure {
    UsageError {
        message: format!(
            "--config-only needs a 0.7 tree: {} is {class}",
            repo.display()
        ),
        entity_ref: Some(repo.display().to_string()),
        remediation: "name the main checkout of a 0.7 tree with --repo".to_owned(),
    }
    .into()
}

/// Makes `scratch` afresh and copies into it each configuration target of
/// `found`, its configuration report and the user file at `user_output`
/// that exists, which the conversion then keeps or skips as the real run
/// would.
fn prepare_scratch(
    scratch: &Path,
    found: &Repo,
    user_output: &Path,
    scratch_user: &Path,
) -> io::Result<()> {
    match fs::remove_dir_all(scratch) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(error),
        Ok(()) | Err(_) => {}
    }
    fs::create_dir_all(scratch)?;
    let report = format!("{}{REPORT_FILE}", Repo::IMPORT_DIR_REL);
    let targets = [Repo::CONFIG_REL, Repo::LOCAL_CONFIG_REL, report.as_str()].map(|rel| {
        let native: PathBuf = rel.split('/').collect();
        (found.main_root.join(&native), scratch.join(native))
    });
    let user = (user_output.to_path_buf(), scratch_user.to_path_buf());
    for (target, copy) in targets.into_iter().chain([user]) {
        if target.is_file() {
            if let Some(parent) = copy.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::copy(&target, &copy)?;
        }
    }
    Ok(())
}

/// One configuration report row: file, key, target, what became of the
/// value and why.
fn config_row(row: &ReportRow) -> String {
    let action = match row.action {
        ConfigAction::Applied => "applied",
        ConfigAction::Reported => "reported",
        ConfigAction::Dropped => "dropped",
        ConfigAction::Unmapped => "unmapped",
    };
    let reason = row
        .reason
        .as_ref()
        .map_or_else(String::new, |reason| format!(": {reason}"));
    format!(
        "{}\t{}\t{}\t{action}{reason}\n",
        row.file,
        row.key,
        row.target.as_deref().unwrap_or("-")
    )
}

/// `eawf import --registry`: imports the 0.7 registry, `~/.eawf/registry.json`,
/// into the selected instance's registry, holding the hub's lock open for
/// reading meanwhile so no hub of the instance starts and writes the
/// registry too. A running hub refuses it with `hub_running`, exit 4.
fn import_the_registry(
    invocation: &Invocation,
    user: &User,
    roots: &UserRoots,
    dry_run: bool,
) -> Result<(), Failure> {
    let _stopped = match hub_lock(roots)? {
        HubLock::Running => {
            return Err(refuse(
                invocation,
                vec![refusal(
                    ErrorCode::HubRunning,
                    "hub_running: the hub of this instance runs and is the only writer of its registry".to_owned(),
                    None,
                    "run eawf hub stop, then eawf import --registry, then eawf hub restart",
                )],
            ));
        }
        HubLock::Stopped(file) => Some(file),
        HubLock::NeverStarted => None,
    };
    let source = user.home.join(".eawf").join(REGISTRY_FILE);
    let now = utc_now()?;
    let import = import_registry(&source, &roots.hub_home, &now, dry_run).map_err(|error| {
        let code = match &error {
            registry::ImportError::Io { .. } => Some(ErrorCode::UsageError),
            registry::ImportError::Source { .. }
            | registry::ImportError::Registry(RegistryError::Parse { .. }) => {
                Some(ErrorCode::SchemaValidationFailed)
            }
            registry::ImportError::Registry(RegistryError::Io { .. }) => None,
        };
        codeless_or(
            invocation,
            code,
            &error.to_string(),
            Some(source.display().to_string()),
            "the 0.7 registry is read from this file; fix it, then run eawf import --registry again",
        )
    })?;
    let rows: Vec<String> = import.rows.iter().map(ToString::to_string).collect();
    if invocation.json {
        return print_envelope(
            "import",
            json!({
                "outcome": "registry",
                "dry_run": dry_run,
                "rows": rows,
                "archive": import.archive,
            }),
        );
    }
    let mut text: String = rows.iter().map(|row| format!("{row}\n")).collect();
    if !dry_run {
        text.push_str(&format!(
            "the 0.7 registry is copied to {}\n",
            import.archive.display()
        ));
    }
    print_text(&text);
    Ok(())
}

/// What the lock on the instance's `hub.json` says about its hub.
enum HubLock {
    /// No hub of the instance ever started: there is no `hub.json`.
    NeverStarted,
    /// A hub holds the lock.
    Running,
    /// No hub runs; the file holds a shared lock, so none starts while it
    /// is open.
    Stopped(File),
}

/// Probes the lock a running hub holds exclusively on its `hub.json` by
/// taking it shared.
///
/// # Errors
///
/// Returns a defect when the file exists but cannot be opened or probed.
fn hub_lock(roots: &UserRoots) -> Result<HubLock, Failure> {
    let defect =
        |error: io::Error| Failure::Defect(format!("{}: {error}", roots.hub_json.display()));
    let file = match File::open(&roots.hub_json) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(HubLock::NeverStarted),
        Err(error) => return Err(defect(error)),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(HubLock::Stopped(file)),
        Err(TryLockError::WouldBlock) => Ok(HubLock::Running),
        Err(TryLockError::Error(error)) => Err(defect(error)),
    }
}

/// Returns the current UTC time to the second.
fn utc_now() -> Result<UtcTimestamp, Failure> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| Failure::Defect(error.to_string()))?
        .as_secs();
    eawf_layout::civil::rfc3339_seconds(seconds)
        .parse()
        .map_err(|error: eawf_model::seal::FormError| Failure::Defect(error.to_string()))
}
