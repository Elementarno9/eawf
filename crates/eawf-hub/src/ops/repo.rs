//! The `repo` operations: init, add, move, remove, prune and hand-over.
//!
//! Each runs on the registry task, alone, and checks everything before it
//! writes anything, so a refusal leaves the registry, `owner.json` and the
//! repository as they were. Paths in requests are absolute: the hub never
//! resolves one against its own working directory.

use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eawf_config::catalogue::CATALOGUE;
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_git::repo::Location;
use eawf_layout::{
    Class, CommittedWriter, DiscoverError, Env, GITATTRIBUTES_BLOCK, GITIGNORE_BLOCK, Instance,
    Repo,
};
use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::ProjectCode;
use eawf_model::repo_ops::{
    Classified, InitQuestion, InitWorkspace, RepoAddParams, RepoCodeParams, RepoEntry,
    RepoHandoverAnswer, RepoHandoverParams, RepoInitAnswer, RepoInitParams, RepoMoveParams,
    RepoPruneAnswer, RepoPruneParams, RepoRemoveAnswer, RepoState,
};
use eawf_model::status::Lifecycle as _;
use eawf_store::committed;
use eawf_store::registry::{self as store, Registry, RepoId};
use serde::Deserialize;

use super::workspace::{detach, join, not_elsewhere, workspace_key};
use super::{Call, Method, Reply, params};
use crate::index::is_terminal;
use crate::instance::InstanceRecord;
use crate::ownership::{self, Owner, WriterLock};
use crate::registry::{Identity, Refusal, RegistryTask, answer, now};
use crate::repo_state::RepoError;
use crate::server::Hub;

/// The methods this module serves.
pub const METHODS: &[Method] = &[
    Method {
        name: "repo.add",
        handler: add,
    },
    Method {
        name: "repo.handover",
        handler: handover_method,
    },
    Method {
        name: "repo.init",
        handler: init,
    },
    Method {
        name: "repo.move",
        handler: move_method,
    },
    Method {
        name: "repo.prune",
        handler: prune,
    },
    Method {
        name: "repo.remove",
        handler: remove,
    },
];

/// The file in the parent of the hub homes listing every installed
/// instance.
const INSTANCES_FILE: &str = "instances.json";

/// The integration branch of a repository whose remote names no default.
const FALLBACK_BRANCH: &str = "main";

/// The rule profile every repository runs.
const CORE_PROFILE: &str = "core";

/// The longest project code a directory name gives.
const DERIVED_CODE_MAX: usize = 16;

/// The first line of every written `.ea/config.toml`: the release asset
/// holding this build's configuration schema.
const SCHEMA_LINE: &str = concat!(
    "#:schema https://github.com/Elementarno9/eawf/releases/download/v",
    env!("CARGO_PKG_VERSION"),
    "/config.schema.json"
);

/// The `schema_version` a new repository file carries: the store format
/// this build writes.
const SCHEMA_VERSION: &str = "2.0";

/// Returns the answer form of the registry entry `entry`; its state is
/// `missing` when the main checkout is gone and `idle` otherwise.
#[must_use]
pub fn entry_answer(entry: &store::RepoEntry) -> RepoEntry {
    RepoEntry {
        code: entry.code.clone(),
        repo_id: entry.repo_id.to_string(),
        workspace: entry.workspace.clone(),
        state: if entry.main_root.is_dir() {
            RepoState::Idle
        } else {
            RepoState::Missing
        },
        registered_at: entry.registered_at.clone(),
        main_root: entry.main_root.clone(),
        common_dir: entry.common_dir.clone(),
    }
}

/// One installed instance, as `instances.json` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Installed {
    /// The instance name.
    name: String,
    /// Its hub home.
    hub_home: PathBuf,
}

/// The step of a hand-over a [`HandoverProbe`] sees.
pub trait HandoverProbe {
    /// Called once the registry is written without the entry and before
    /// `owner.json` names the target; `Break` stops the hand-over there,
    /// as a crash would, releasing the writer lock.
    fn registry_written(&mut self) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }
}

impl HandoverProbe for () {}

/// Serves `repo.init`.
fn init(call: Call) -> Reply {
    Box::pin(async move {
        let request: RepoInitParams = params(call.params)?;
        answer(call.hub, "repo.init", move |task| init_repo(task, &request)).await
    })
}

/// Serves `repo.add`.
fn add(call: Call) -> Reply {
    Box::pin(async move {
        let request: RepoAddParams = params(call.params)?;
        answer(call.hub, "repo.add", move |task| {
            let dir = absolute_dir(&request.path)?;
            let workspace = request
                .workspace
                .as_deref()
                .map(workspace_key)
                .transpose()?;
            let tree = Tree::of(&dir)?;
            let repo = tree.managed(&dir)?;
            register(task, &tree, &repo, workspace.map(InitWorkspaceKey::Join))
        })
        .await
    })
}

/// Serves `repo.move`.
fn move_method(call: Call) -> Reply {
    Box::pin(async move {
        let request: RepoMoveParams = params(call.params)?;
        answer(call.hub, "repo.move", move |task| move_repo(task, &request)).await
    })
}

/// Serves `repo.remove`.
fn remove(call: Call) -> Reply {
    Box::pin(async move {
        let request: RepoCodeParams = params(call.params)?;
        if let Err(refusal) = refuse_live_runs(&call.hub, &request.code).await {
            return answer(call.hub, "repo.remove", move |_| Err::<(), _>(refusal)).await;
        }
        let closed = match call.hub.repos.close(&request.code).await {
            Ok(closed) => closed,
            Err(error) => {
                return answer(call.hub, "repo.remove", move |_| Err::<(), _>(busy(&error))).await;
            }
        };
        answer(call.hub, "repo.remove", move |task| {
            let removed = remove_repo(task, &request.code);
            drop(closed);
            removed
        })
        .await
    })
}

/// Serves `repo.prune`.
fn prune(call: Call) -> Reply {
    Box::pin(async move {
        let request: RepoPruneParams = params(call.params)?;
        answer(call.hub, "repo.prune", move |task| {
            task.update(|registry| {
                let missing: Vec<ProjectCode> = registry
                    .repos
                    .values()
                    .filter(|entry| !entry.main_root.is_dir())
                    .map(|entry| entry.code.clone())
                    .collect();
                if request.yes {
                    for code in &missing {
                        detach(registry, code);
                        registry.repos.remove(code.as_str());
                    }
                }
                let removed = if request.yes {
                    missing.clone()
                } else {
                    Vec::new()
                };
                Ok(RepoPruneAnswer { missing, removed })
            })
        })
        .await
    })
}

/// Serves `repo.handover`.
fn handover_method(call: Call) -> Reply {
    Box::pin(async move {
        let request: RepoHandoverParams = params(call.params)?;
        // A hand-over to this instance changes nothing, and an orphan
        // claim is refused by its own check, so neither waits on a Run.
        let moves = !request.force_orphan
            && request.to_instance != call.hub.registry.identity().instance.as_str();
        if moves && let Err(refusal) = refuse_live_runs(&call.hub, &request.code).await {
            return answer(call.hub, "repo.handover", move |_| Err::<(), _>(refusal)).await;
        }
        let closed = match call.hub.repos.close(&request.code).await {
            Ok(closed) => closed,
            Err(error) => {
                return answer(call.hub, "repo.handover", move |_| {
                    Err::<(), _>(busy(&error))
                })
                .await;
            }
        };
        answer(call.hub, "repo.handover", move |task| {
            let handed = handover(task, &request, &mut ());
            drop(closed);
            handed
        })
        .await
    })
}

/// Refuses to let the registered repository `code` go while one of its
/// Runs is not terminal. The Runs are read under the repository's
/// mutation guard, so a Run move in flight is counted; the repository is
/// recovered first when no request has loaded it, as a Run left live by
/// an earlier hub still blocks. A code this registry does not hold, or
/// whose main checkout is gone, passes: the operation that follows
/// refuses or drops it.
///
/// # Errors
///
/// Refuses with `child_scope_active` naming each live Run with its
/// status, with the recovery's own code when the repository cannot be
/// opened (such as `store_format_newer`), and answers
/// [`Refusal::Internal`] when the registry or the `run` stream cannot be
/// read.
async fn refuse_live_runs(hub: &Arc<Hub>, code: &ProjectCode) -> Result<(), Refusal> {
    let owned = Arc::clone(hub);
    let registry = tokio::task::spawn_blocking(move || owned.registry.read())
        .await
        .map_err(|error| Refusal::Internal(error.to_string()))??;
    let Some(entry) = registry
        .repos
        .get(code.as_str())
        .filter(|entry| entry.main_root.is_dir())
    else {
        return Ok(());
    };
    let repo = Repo {
        main_root: entry.main_root.clone(),
        class: Class::Managed,
    };
    let state = hub.repos.open(code, &repo).await.map_err(|error| {
        Refusal::Domain(DomainError {
            code: error.code(),
            message: error.to_string(),
            entity_ref: Some(code.as_str().to_owned()),
            guard: None,
            remediation: String::new(),
        })
    })?;
    let alone = state.mutating().await;
    let runs = state
        .load_runs_locked(&alone)
        .await
        .map_err(|error| Refusal::Internal(error.to_string()))?;
    let live: Vec<String> = state.read(|index| {
        index
            .runs(runs)
            .filter(|(_, status)| !is_terminal(*status))
            .map(|(key, status)| format!("{key} ({})", status.as_str()))
            .collect()
    });
    if live.is_empty() {
        return Ok(());
    }
    Err(Refusal::new(
        ErrorCode::ChildScopeActive,
        format!("{code} has live Runs: {}", live.join(", ")),
        "wait until each Run ends or cancel it, then run the command again",
    ))
}

/// The refusal of a repository whose writer could not be stopped.
fn busy(error: &RepoError) -> Refusal {
    Refusal::new(
        error.code(),
        error.to_string(),
        "retry once its requests are done",
    )
}

/// A workspace choice whose key is checked.
#[derive(Debug, Clone)]
enum InitWorkspaceKey {
    /// Join this existing workspace.
    Join(ProjectCode),
    /// Create this workspace.
    Create(ProjectCode),
}

/// Where a directory sits: its main checkout, the class of that checkout's
/// `.ea/` (`None` when it has none of a known class) and its git
/// location (`None` outside git).
#[derive(Debug, Clone)]
struct Tree {
    main_root: PathBuf,
    class: Option<Class>,
    location: Option<Location>,
}

impl Tree {
    /// Locates `dir` with git and classifies its main checkout.
    ///
    /// # Errors
    ///
    /// Refuses a bare repository with `repo_not_registered`, and answers
    /// [`Refusal::Internal`] when git cannot be run.
    fn of(dir: &Path) -> Result<Self, Refusal> {
        let location = eawf_git::repo::locate(dir)
            .map_err(|error| Refusal::internal("cannot locate", dir, error))?;
        if location.as_ref().is_some_and(|location| location.bare) {
            return Err(bare());
        }
        // The hub's own environment never names the repository.
        match Repo::discover(dir, &Env::default()) {
            Ok(repo) => Ok(Self {
                main_root: repo.main_root,
                class: Some(repo.class),
                location,
            }),
            Err(DiscoverError::NotManaged { main_root }) => Ok(Self {
                main_root,
                class: None,
                location,
            }),
            Err(DiscoverError::Bare) => Err(bare()),
            Err(error @ (DiscoverError::LinkedWorktree { .. } | DiscoverError::Git { .. })) => {
                Err(Refusal::internal("cannot locate", dir, error))
            }
        }
    }

    /// Returns the managed repository of this tree.
    ///
    /// # Errors
    ///
    /// Refuses a tree with no `.ea/` with `repo_not_registered`, a 0.7
    /// tree with `store_upgrade_required` and a 0.6 tree with
    /// `schema_validation_failed`.
    fn managed(&self, dir: &Path) -> Result<Repo, Refusal> {
        match self.class {
            Some(Class::Managed) => Ok(Repo {
                main_root: self.main_root.clone(),
                class: Class::Managed,
            }),
            Some(Class::Legacy07) => Err(Refusal::new(
                ErrorCode::StoreUpgradeRequired,
                "0.7 layout",
                "run eawf import",
            )),
            Some(Class::Legacy06) => Err(Refusal::new(
                ErrorCode::SchemaValidationFailed,
                "0.6 layout: eawf 0.1 reads no 0.6 tree",
                "upgrade the tree with eawf 0.7.4, then run eawf import",
            )),
            None => Err(Refusal::new(
                ErrorCode::RepoNotRegistered,
                format!("not an eawf repository: {}", dir.display()),
                "run eawf init",
            )),
        }
    }

    /// Returns the common directory and the `repo_id` of this tree: of git's
    /// common directory, or of the main checkout outside git.
    fn identity(&self) -> Result<(Option<PathBuf>, RepoId), Refusal> {
        let common_dir = self
            .location
            .as_ref()
            .map(|location| location.common_dir.clone());
        let hashed = common_dir.as_deref().unwrap_or(&self.main_root);
        let id = store::repo_id(hashed)
            .map_err(|error| Refusal::internal("cannot identify", hashed, error))?;
        Ok((common_dir, id))
    }
}

/// The refusal of a bare repository.
fn bare() -> Refusal {
    Refusal::new(
        ErrorCode::RepoNotRegistered,
        "bare repository: eawf needs a checkout",
        "run git worktree add <dir> or clone without --bare",
    )
}

/// Returns `path` when it is an absolute path to a directory.
///
/// # Errors
///
/// Refuses a relative path with `schema_validation_failed`, as the hub
/// never resolves one against its own working directory, and a path that
/// names no directory with `repo_not_registered`.
fn absolute_dir(path: &Path) -> Result<PathBuf, Refusal> {
    if !path.is_absolute() {
        return Err(Refusal::new(
            ErrorCode::SchemaValidationFailed,
            format!("{} is not an absolute path", path.display()),
            "send the absolute path; the hub never resolves a path against its own working directory",
        ));
    }
    if !path.is_dir() {
        return Err(Refusal::new(
            ErrorCode::RepoNotRegistered,
            format!("no such directory: {}", path.display()),
            "",
        ));
    }
    Ok(path.to_path_buf())
}

/// Returns `project.code` of the committed `.ea/config.toml` of `repo`.
///
/// # Errors
///
/// Refuses a file that is missing, unreadable or fails its closed model
/// with `schema_validation_failed`.
fn project_code(repo: &Repo) -> Result<ProjectCode, Refusal> {
    let path = repo.config();
    let text = fs::read_to_string(&path).map_err(|error| {
        Refusal::new(
            ErrorCode::SchemaValidationFailed,
            format!("cannot read {}: {error}", path.display()),
            "",
        )
    })?;
    load_config(&text).map(|file| file.project.code)
}

/// Loads `text` as the repository file through the configuration
/// catalogue, so a written file is exactly what every reader accepts.
fn load_config(text: &str) -> Result<eawf_config::model::RepositoryFile, Refusal> {
    let inputs = LayerInputs {
        repository: Some(LayerText {
            file: Repo::CONFIG_REL,
            text,
        }),
        ..LayerInputs::default()
    };
    let refused = |error: &dyn std::fmt::Display| {
        Refusal::new(ErrorCode::SchemaValidationFailed, error.to_string(), "")
    };
    load::layers(&CATALOGUE, &inputs)
        .map_err(|error| refused(&error))?
        .repository
        .map(|file| file.model)
        .ok_or_else(|| refused(&"the repository file is missing"))
}

/// Checks that this instance may claim `repo` for `code`, and takes its
/// writer lock when nobody claimed it yet, so no other hub claims it
/// meanwhile.
///
/// Returns the lock to hold until the claim is written; `None` when this
/// instance owns the repository already.
///
/// # Errors
///
/// Refuses with `repo_owned_by_instance` when another instance owns the
/// repository or another process holds its writer lock, and with
/// `owner_instance_missing` when `owner.json` does not parse.
pub(crate) fn claimable(
    identity: &Identity,
    repo: &Repo,
    code: &ProjectCode,
) -> Result<Option<WriterLock>, Refusal> {
    let owner = ownership::read(repo)
        .map_err(|error| Refusal::internal("cannot read the owner of", &repo.main_root, error))?;
    match owner {
        Owner::Claimed(record) if record.instance == identity.instance.as_str() => Ok(None),
        Owner::Claimed(record) => Err(owned_by(code, &record.instance, &record.version, identity)),
        Owner::Unreadable(error) => Err(Refusal::new(
            ErrorCode::OwnerInstanceMissing,
            format!("{code} has an unreadable owner.json ({error})"),
            format!(
                "run eawf repo handover {code} --to {} --force-orphan",
                identity.instance.as_str()
            ),
        )),
        Owner::Unclaimed => lock(repo, code).map(Some),
    }
}

/// Takes the writer lock of `repo`.
///
/// # Errors
///
/// Refuses with `repo_owned_by_instance` when another process holds it.
fn lock(repo: &Repo, code: &ProjectCode) -> Result<WriterLock, Refusal> {
    WriterLock::try_take(repo)
        .map_err(|error| Refusal::internal("cannot lock", &repo.main_root, error))?
        .ok_or_else(|| {
            Refusal::new(
                ErrorCode::RepoOwnedByInstance,
                format!("{code}: another hub holds its writer lock"),
                "stop the other hub, or hand the repository over from it with eawf repo handover",
            )
        })
}

/// The refusal of a repository another instance owns.
fn owned_by(code: &ProjectCode, owner: &str, version: &str, identity: &Identity) -> Refusal {
    Refusal::new(
        ErrorCode::RepoOwnedByInstance,
        format!("{code} is owned by instance {owner} (eawf {version})"),
        format!(
            "run eawf repo handover {code} --to {}",
            identity.instance.as_str()
        ),
    )
}

/// Writes `owner.json` of `repo` for this instance.
pub(crate) fn claim(identity: &Identity, repo: &Repo) -> Result<(), Refusal> {
    ownership::write(repo, &identity.owner_record()?)
        .map_err(|error| Refusal::internal("cannot claim", &repo.main_root, error))
}

/// The refusal of a code this registry does not hold.
fn not_registered(code: &ProjectCode) -> Refusal {
    Refusal::new(
        ErrorCode::RepoNotRegistered,
        format!("{code} is not registered on this instance"),
        "run eawf repo add <path>",
    )
}

/// Checks a workspace choice for `code` against `registry`.
///
/// # Errors
///
/// Refuses joining a missing workspace with `workspace_not_registered`,
/// creating an existing one with `workspace_already_registered`, and a
/// code that belongs to another workspace with
/// `cross_workspace_mutation_forbidden`.
fn check_workspace(
    registry: &Registry,
    choice: &InitWorkspaceKey,
    code: &ProjectCode,
) -> Result<(), Refusal> {
    match choice {
        InitWorkspaceKey::Join(key) => {
            if !registry.workspaces.contains_key(key.as_str()) {
                return Err(Refusal::new(
                    ErrorCode::WorkspaceNotRegistered,
                    format!("workspace {key} is not registered"),
                    format!("create it with eawf workspace add {key} --member {code}"),
                ));
            }
            not_elsewhere(registry, key, code)
        }
        InitWorkspaceKey::Create(key) => {
            if registry.workspaces.contains_key(key.as_str()) {
                return Err(Refusal::new(
                    ErrorCode::WorkspaceAlreadyRegistered,
                    format!("workspace {key} is registered already"),
                    format!("join it instead with --workspace {key}"),
                ));
            }
            Ok(())
        }
    }
}

/// Applies a checked workspace choice for the registered `code`.
fn apply_workspace(registry: &mut Registry, choice: &InitWorkspaceKey, code: &ProjectCode) {
    let key = match choice {
        InitWorkspaceKey::Join(key) => key,
        InitWorkspaceKey::Create(key) => {
            registry.workspaces.insert(
                key.as_str().to_owned(),
                store::Workspace {
                    key: key.clone(),
                    title: None,
                    charter: None,
                    members: Vec::new(),
                },
            );
            key
        }
    };
    join(registry, key, code);
}

/// Registers the managed `repo` found as `tree` and claims it.
///
/// A repository registered here already is answered as it is, after its
/// `owner.json` is claimed again when it was deleted.
///
/// # Errors
///
/// Refuses a shadow import's folder with `repo_not_registered`; with
/// `project_code_taken` when the code is registered at another path,
/// with the refusals of [`claimable`] and [`check_workspace`], and with
/// those of reading the code.
fn register(
    task: &RegistryTask,
    tree: &Tree,
    repo: &Repo,
    workspace: Option<InitWorkspaceKey>,
) -> Result<RepoEntry, Refusal> {
    crate::shadow::refuse_registration(&task.identity().hub_home, &repo.main_root)?;
    let code = project_code(repo)?;
    let (common_dir, repo_id) = tree.identity()?;
    let identity = task.identity();
    task.update(|registry| {
        if let Some(entry) = registry.repos.get(code.as_str()) {
            if entry.repo_id != repo_id {
                return Err(code_taken(&code, &entry.main_root));
            }
            if let Some(_lock) = claimable(identity, repo, &code)? {
                claim(identity, repo)?;
            }
            return Ok(entry_answer(entry));
        }
        let _lock = claimable(identity, repo, &code)?;
        if let Some(choice) = &workspace {
            check_workspace(registry, choice, &code)?;
        }
        let entry = store::RepoEntry {
            code: code.clone(),
            repo_id,
            main_root: repo.main_root.clone(),
            common_dir,
            workspace: None,
            registered_at: now()?,
        };
        claim(identity, repo)?;
        registry.repos.insert(code.as_str().to_owned(), entry);
        if let Some(choice) = &workspace {
            apply_workspace(registry, choice, &code);
        }
        Ok(entry_answer(&registry.repos[code.as_str()]))
    })
}

/// Registers the managed tree `dir` lies in when its `owner.json` names
/// this instance but the registry holds no entry for it, as a hand-over
/// to this instance, or one from it that stopped after its registry
/// write, leaves it: the sealed hand-over was the explicit act, so no
/// question is asked.
///
/// Returns the registered code, or `None` when the tree has no
/// `owner.json` or an unreadable one.
///
/// # Errors
///
/// Refuses a tree whose `owner.json` names another instance with
/// `repo_owned_by_instance`, and returns the refusals of [`register`],
/// among them `project_code_taken` when this registry holds the code at
/// another path.
pub(crate) fn adopt(task: &RegistryTask, dir: &Path) -> Result<Option<ProjectCode>, Refusal> {
    let tree = Tree::of(dir)?;
    let Ok(repo) = tree.managed(dir) else {
        return Ok(None);
    };
    let owner = ownership::read(&repo)
        .map_err(|error| Refusal::internal("cannot read the owner of", &repo.main_root, error))?;
    match owner {
        Owner::Claimed(record) if record.instance == task.identity().instance.as_str() => {
            register(task, &tree, &repo, None).map(|entry| Some(entry.code))
        }
        Owner::Claimed(record) => Err(owned_by(
            &project_code(&repo)?,
            &record.instance,
            &record.version,
            task.identity(),
        )),
        Owner::Unclaimed | Owner::Unreadable(_) => Ok(None),
    }
}

/// The refusal of a code registered at another path.
fn code_taken(code: &ProjectCode, main_root: &Path) -> Refusal {
    Refusal::new(
        ErrorCode::ProjectCodeTaken,
        format!("{code} is registered at {}", main_root.display()),
        format!("choose another code, or run eawf repo move {code} <path>"),
    )
}

/// Serves `repo.init`: creates the project on a tree with no `.ea/`, and
/// registers a managed one.
fn init_repo(task: &RegistryTask, request: &RepoInitParams) -> Result<RepoInitAnswer, Refusal> {
    let cwd = absolute_dir(&request.cwd)?;
    let workspace = match &request.workspace {
        InitWorkspace::None => None,
        InitWorkspace::Join(key) => Some(InitWorkspaceKey::Join(workspace_key(key)?)),
        InitWorkspace::Create(key) => Some(InitWorkspaceKey::Create(workspace_key(key)?)),
    };
    let tree = Tree::of(&cwd)?;
    let Some(location) = &tree.location else {
        return Err(Refusal::new(
            ErrorCode::RepoNotRegistered,
            format!("not a git repository: {}", cwd.display()),
            "run git init, or answer yes to let eawf run it",
        ));
    };
    if location.linked() {
        return Err(Refusal::new(
            ErrorCode::RepoNotRegistered,
            format!(
                "this is a linked worktree of {}; eawf lives in the main checkout",
                tree.main_root.display()
            ),
            "run eawf init there",
        ));
    }
    if tree.class.is_some() {
        let repo = tree.managed(&cwd)?;
        let entry = if request.dry_run || request.plan_only {
            preview_entry(&tree, project_code(&repo)?)?
        } else {
            register(task, &tree, &repo, workspace)?
        };
        return Ok(RepoInitAnswer {
            entry,
            classified: Classified::Managed,
            files_written: Vec::new(),
            staged: Vec::new(),
            commit: None,
            questions: Vec::new(),
        });
    }
    create(task, &tree, request, workspace)
}

/// The project settings a new project gets, each answer or its default.
struct Settings {
    code: ProjectCode,
    name: String,
    profiles: Vec<String>,
    integration_branch: String,
}

impl Settings {
    /// Takes each answer of `request`, or its default for the main
    /// checkout `main_root`.
    fn of(request: &RepoInitParams, main_root: &Path) -> Result<Self, Refusal> {
        let folder = main_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let code_text = request
            .code
            .clone()
            .unwrap_or_else(|| derived_code(&folder));
        let code = code_text
            .parse()
            .map_err(|error: eawf_model::keys::KeyError| {
                Refusal::new(
                    ErrorCode::SchemaValidationFailed,
                    error.to_string(),
                    "choose a project code with --code",
                )
            })?;
        let mut profiles = vec![CORE_PROFILE.to_owned()];
        for profile in &request.profiles {
            if !profiles.contains(profile) {
                profiles.push(profile.clone());
            }
        }
        let integration_branch = match &request.integration_branch {
            Some(branch) => branch.clone(),
            None => eawf_git::repo::origin_default_branch(main_root)
                .map_err(|error| Refusal::internal("cannot read origin/HEAD of", main_root, error))?
                .unwrap_or_else(|| FALLBACK_BRANCH.to_owned()),
        };
        Ok(Self {
            code,
            name: request.name.clone().unwrap_or(folder),
            profiles,
            integration_branch,
        })
    }

    /// Renders the repository file and checks it through the catalogue.
    ///
    /// # Errors
    ///
    /// Refuses a name, profile or branch the file's model refuses with
    /// `schema_validation_failed`.
    fn config_text(&self) -> Result<String, Refusal> {
        let profiles: Vec<String> = self
            .profiles
            .iter()
            .map(|profile| quoted(profile))
            .collect();
        let text = format!(
            "{SCHEMA_LINE}\nschema_version = {}\n\n[project]\ncode = {}\nname = {}\n\n[rules]\nprofiles = [{}]\n\n[vcs]\nintegration_branch = {}\n",
            quoted(SCHEMA_VERSION),
            quoted(self.code.as_str()),
            quoted(&self.name),
            profiles.join(", "),
            quoted(&self.integration_branch),
        );
        load_config(&text)?;
        Ok(text)
    }

    /// Returns the questions of `eawf init` with these defaults.
    fn questions(&self, commit: bool) -> Vec<InitQuestion> {
        let question = |id: &str, default: String| InitQuestion {
            id: id.to_owned(),
            default,
        };
        vec![
            question("code", self.code.as_str().to_owned()),
            question("name", self.name.clone()),
            question("profiles", self.profiles.join(",")),
            question("integration_branch", self.integration_branch.clone()),
            question("workspace", "none".to_owned()),
            question("commit", commit.to_string()),
        ]
    }
}

/// Returns the project code a folder name gives: upper-cased, every other
/// character mapped to `-`, `P` put first when it starts with a digit, cut
/// at 16 characters.
fn derived_code(folder: &str) -> String {
    let mut code: String = folder
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '-'
            }
        })
        .collect();
    if code.starts_with(|c: char| c.is_ascii_digit()) {
        code.insert(0, 'P');
    }
    code.chars().take(DERIVED_CODE_MAX).collect()
}

/// Renders `text` as a TOML basic string: JSON's string escapes are a
/// subset of TOML's.
fn quoted(text: &str) -> String {
    serde_json::to_string(text).unwrap_or_default()
}

/// Returns the entry a registration of `tree` under `code` would write.
fn preview_entry(tree: &Tree, code: ProjectCode) -> Result<RepoEntry, Refusal> {
    let (common_dir, repo_id) = tree.identity()?;
    Ok(RepoEntry {
        code,
        repo_id: repo_id.to_string(),
        workspace: None,
        state: RepoState::Idle,
        registered_at: now()?,
        main_root: tree.main_root.clone(),
        common_dir,
    })
}

/// Creates a project: writes the committed files and the managed git blocks, claims
/// the repository, registers it, then stages the committed files and
/// commits them when asked.
fn create(
    task: &RegistryTask,
    tree: &Tree,
    request: &RepoInitParams,
    workspace: Option<InitWorkspaceKey>,
) -> Result<RepoInitAnswer, Refusal> {
    let settings = Settings::of(request, &tree.main_root)?;
    let config = settings.config_text()?;
    let repo = Repo {
        main_root: tree.main_root.clone(),
        class: Class::Managed,
    };
    let committed_paths = committed_paths(&repo);
    let mut files_written: Vec<String> = committed_paths.iter().map(|path| slashed(path)).collect();
    files_written.extend([".gitignore".to_owned(), ".gitattributes".to_owned()]);
    if request.dry_run || request.plan_only {
        return Ok(RepoInitAnswer {
            entry: preview_entry(tree, settings.code.clone())?,
            classified: Classified::NotManaged,
            files_written: if request.plan_only {
                Vec::new()
            } else {
                files_written
            },
            staged: Vec::new(),
            commit: None,
            questions: if request.plan_only {
                settings.questions(request.commit)
            } else {
                Vec::new()
            },
        });
    }
    let (common_dir, repo_id) = tree.identity()?;
    let identity = task.identity();
    let code = settings.code.clone();
    let entry = task.update(|registry| {
        if let Some(entry) = registry.repos.get(code.as_str()) {
            return Err(code_taken(&code, &entry.main_root));
        }
        let _lock = claimable(identity, &repo, &code)?;
        if let Some(choice) = &workspace {
            check_workspace(registry, choice, &code)?;
        }
        let written = |error: eawf_store::error::StoreError| {
            Refusal::internal("cannot write in", &repo.main_root, error)
        };
        committed::write_file(
            &repo,
            Path::new(Repo::CONFIG_REL),
            config.as_bytes(),
            Some(&CommittedWriter::init()),
        )
        .map_err(written)?;
        committed::append_decisions(&repo, &[], &CommittedWriter::init()).map_err(written)?;
        for (file, block) in [
            (".gitignore", GITIGNORE_BLOCK),
            (".gitattributes", GITATTRIBUTES_BLOCK),
        ] {
            let path = repo.main_root.join(file);
            merge_block(&path, block)
                .map_err(|error| Refusal::internal("cannot write", &path, error))?;
        }
        let entry = store::RepoEntry {
            code: code.clone(),
            repo_id,
            main_root: repo.main_root.clone(),
            common_dir,
            workspace: None,
            registered_at: now()?,
        };
        claim(identity, &repo)?;
        registry.repos.insert(code.as_str().to_owned(), entry);
        if let Some(choice) = &workspace {
            apply_workspace(registry, choice, &code);
        }
        Ok(entry_answer(&registry.repos[code.as_str()]))
    })?;
    let git =
        |error: eawf_git::GitError| Refusal::internal("git failed in", &repo.main_root, error);
    let commit = if request.commit {
        let message = format!("chore: initialise eawf for {code}");
        Some(
            eawf_git::commit::commit_paths(&repo.main_root, &committed_paths, &message)
                .map_err(git)?,
        )
    } else {
        eawf_git::commit::stage_paths(&repo.main_root, &committed_paths).map_err(git)?;
        None
    };
    Ok(RepoInitAnswer {
        entry,
        classified: Classified::NotManaged,
        files_written,
        staged: committed_paths.iter().map(|path| slashed(path)).collect(),
        commit,
        questions: Vec::new(),
    })
}

/// Returns the two committed files of a new project, relative to its main
/// checkout: the repository file and the Decision file.
fn committed_paths(repo: &Repo) -> Vec<PathBuf> {
    [repo.config(), repo.decisions()]
        .into_iter()
        .map(|path| {
            path.strip_prefix(&repo.main_root)
                .map(Path::to_path_buf)
                .unwrap_or(path)
        })
        .collect()
}

/// Returns a relative path with `/` separators, as git and the answer
/// spell repository paths on every platform.
pub(crate) fn slashed(path: &Path) -> String {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Writes `block` into the file at `path`: in place of the block between
/// the same begin and end markers when the file has one, else appended,
/// creating the file when it is absent. The rest of the file is kept.
fn merge_block(path: &Path, block: &str) -> io::Result<()> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error),
    };
    let begin = block.lines().next().unwrap_or_default();
    let end = block.lines().last().unwrap_or_default();
    let merged = match (text.find(begin), text.find(end)) {
        (Some(start), Some(stop)) if stop > start => {
            let after = text[stop..]
                .find('\n')
                .map_or(text.len(), |newline| stop + newline + 1);
            format!("{}{block}{}", &text[..start], &text[after..])
        }
        _ if text.is_empty() || text.ends_with('\n') => format!("{text}{block}"),
        _ => format!("{text}\n{block}"),
    };
    if merged == text {
        return Ok(());
    }
    fs::write(path, merged)
}

/// Moves the registration of `request.code` to `request.path` and
/// claims it there, releasing the old location when it still exists. A
/// shadow import's folder is refused with `repo_not_registered`.
fn move_repo(task: &RegistryTask, request: &RepoMoveParams) -> Result<RepoEntry, Refusal> {
    let dir = absolute_dir(&request.path)?;
    let tree = Tree::of(&dir)?;
    let repo = tree.managed(&dir)?;
    let identity = task.identity();
    crate::shadow::refuse_registration(&identity.hub_home, &repo.main_root)?;
    task.update(|registry| {
        let code = &request.code;
        let Some(old) = registry.repos.get(code.as_str()).cloned() else {
            return Err(not_registered(code));
        };
        let found = project_code(&repo)?;
        if found != *code {
            return Err(Refusal::new(
                ErrorCode::SchemaValidationFailed,
                format!("{} holds project code {found}, not {code}", dir.display()),
                "",
            ));
        }
        let (common_dir, repo_id) = tree.identity()?;
        let _lock = claimable(identity, &repo, code)?;
        claim(identity, &repo)?;
        if old.main_root != repo.main_root {
            let previous = Repo {
                main_root: old.main_root.clone(),
                class: Class::Managed,
            };
            ownership::release(&previous)
                .map_err(|error| Refusal::internal("cannot release", &previous.main_root, error))?;
        }
        let entry = store::RepoEntry {
            repo_id,
            main_root: repo.main_root.clone(),
            common_dir,
            ..old
        };
        let answer = entry_answer(&entry);
        registry.repos.insert(code.as_str().to_owned(), entry);
        Ok(answer)
    })
}

/// Removes `code`: releases it by deleting its `owner.json`, then writes the
/// registry without its entry and its workspace membership; the writer
/// lock is held until the registry is written.
fn remove_repo(task: &RegistryTask, code: &ProjectCode) -> Result<RepoRemoveAnswer, Refusal> {
    let (answer, lock) = task.update(|registry| {
        let Some(entry) = registry.repos.get(code.as_str()) else {
            return Err(not_registered(code));
        };
        let repo = Repo {
            main_root: entry.main_root.clone(),
            class: Class::Managed,
        };
        let held = if repo.main_root.is_dir() {
            let held = lock(&repo, code)?;
            ownership::release(&repo)
                .map_err(|error| Refusal::internal("cannot release", &repo.main_root, error))?;
            Some(held)
        } else {
            None
        };
        detach(registry, code);
        registry.repos.remove(code.as_str());
        let answer = RepoRemoveAnswer {
            code: code.clone(),
            removed: true,
            blockers: Vec::new(),
        };
        Ok((answer, held))
    })?;
    drop(lock);
    Ok(answer)
}

/// Hands `request.code` to `request.to_instance`. The target and
/// its store format are checked before any change; then, under the writer
/// lock, the registry is written without the entry and only then
/// `owner.json` names the target, so a hand-over stopped between the two
/// leaves the repository with its old owner, which registers it again on
/// its next request. `probe` sees the step between the two writes;
/// production passes `()`.
///
/// # Errors
///
/// Refuses `force_orphan` with `schema_validation_failed`, an unknown code
/// with `repo_not_registered`, a target that is not installed with
/// `owner_instance_missing`, a target that cannot write the store format
/// with `handover_format_unsupported`, and a writer lock held by another
/// process with `repo_owned_by_instance`.
pub fn handover(
    task: &RegistryTask,
    request: &RepoHandoverParams,
    probe: &mut impl HandoverProbe,
) -> Result<RepoHandoverAnswer, Refusal> {
    let identity = task.identity();
    let code = &request.code;
    if request.force_orphan {
        return Err(Refusal::new(
            ErrorCode::SchemaValidationFailed,
            "force_orphan claims a repository this registry does not hold, and the request names no path to find it by",
            "",
        ));
    }
    let target = Instance::parse(&request.to_instance).map_err(|error| {
        Refusal::new(
            ErrorCode::SchemaValidationFailed,
            format!("instance {:?}: {error}", request.to_instance),
            "",
        )
    })?;
    let answer = |done| RepoHandoverAnswer {
        code: code.clone(),
        from_instance: identity.instance.as_str().to_owned(),
        to_instance: target.as_str().to_owned(),
        done,
        blockers: Vec::new(),
    };
    let registry = task.read()?;
    let Some(entry) = registry.repos.get(code.as_str()) else {
        return Err(not_registered(code));
    };
    if target == identity.instance {
        return Ok(answer(true));
    }
    let target_home = installed_home(identity, &target)?;
    let record = InstanceRecord::read(&target_home)
        .map_err(|error| Refusal::Internal(error.to_string()))?
        .ok_or_else(|| not_installed(&target))?;
    let format = identity.store_format;
    if record.store_format.write < format || record.store_format.read_min > format {
        return Err(Refusal::new(
            ErrorCode::HandoverFormatUnsupported,
            format!(
                "instance {} reads store formats {} to {}; {code} is in format {format}",
                target.as_str(),
                record.store_format.read_min,
                record.store_format.write
            ),
            format!("upgrade instance {}", target.as_str()),
        ));
    }
    let repo = Repo {
        main_root: entry.main_root.clone(),
        class: Class::Managed,
    };
    let held = task.update(|registry| {
        if !registry.repos.contains_key(code.as_str()) {
            return Err(not_registered(code));
        }
        let held = lock(&repo, code)?;
        detach(registry, code);
        registry.repos.remove(code.as_str());
        Ok(held)
    })?;
    if probe.registry_written().is_break() {
        drop(held);
        return Ok(answer(false));
    }
    let owner = ownership::OwnerRecord {
        instance: target.as_str().to_owned(),
        hub_home: target_home,
        version: record.version,
        store_format: record.store_format.write,
        claimed_at: now()?,
    };
    ownership::write(&repo, &owner)
        .map_err(|error| Refusal::internal("cannot hand over", &repo.main_root, error))?;
    drop(held);
    Ok(answer(true))
}

/// Returns the hub home of the installed instance `target`, from the
/// `instances.json` in the parent of this hub's home.
///
/// # Errors
///
/// Refuses with `owner_instance_missing` when the file is absent or does
/// not list `target`, and answers [`Refusal::Internal`] when it cannot be
/// read or parsed.
fn installed_home(identity: &Identity, target: &Instance) -> Result<PathBuf, Refusal> {
    let path = identity
        .hub_home
        .parent()
        .unwrap_or(&identity.hub_home)
        .join(INSTANCES_FILE);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(not_installed(target));
        }
        Err(error) => return Err(Refusal::internal("cannot read", &path, error)),
    };
    let installed: Vec<Installed> = serde_json::from_slice(&bytes)
        .map_err(|error| Refusal::internal("cannot parse", &path, error))?;
    installed
        .into_iter()
        .find(|instance| instance.name == target.as_str())
        .map(|instance| instance.hub_home)
        .ok_or_else(|| not_installed(target))
}

/// The refusal of a hand-over target that is not installed.
fn not_installed(target: &Instance) -> Refusal {
    Refusal::new(
        ErrorCode::OwnerInstanceMissing,
        format!("instance {} is not installed", target.as_str()),
        format!(
            "install it with eawf hub install --instance {}",
            target.as_str()
        ),
    )
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;

    use eawf_layout::GITIGNORE_BLOCK;

    use super::{derived_code, merge_block};

    #[test]
    fn derived_code_upper_cases_maps_others_to_dash_prefixes_digits_and_cuts_at_sixteen() {
        assert_eq!(derived_code("my repo.rs"), "MY-REPO-RS");
        assert_eq!(derived_code("9lives"), "P9LIVES");
        assert_eq!(derived_code("abcdefghijklmnopqrst"), "ABCDEFGHIJKLMNOP");
        assert_eq!(derived_code(""), "");
    }

    #[test]
    fn merge_block_creates_appends_and_replaces_only_its_own_block() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(".gitignore");

        merge_block(&path, GITIGNORE_BLOCK)?;
        assert_eq!(fs::read_to_string(&path)?, GITIGNORE_BLOCK);

        fs::write(&path, "target")?;
        merge_block(&path, GITIGNORE_BLOCK)?;
        assert_eq!(
            fs::read_to_string(&path)?,
            format!("target\n{GITIGNORE_BLOCK}")
        );

        let stale = GITIGNORE_BLOCK.replace("AGENTS.override.md\n", "old\n");
        fs::write(&path, format!("a\n{stale}b\n"))?;
        merge_block(&path, GITIGNORE_BLOCK)?;
        assert_eq!(
            fs::read_to_string(&path)?,
            format!("a\n{GITIGNORE_BLOCK}b\n")
        );
        Ok(())
    }
}
