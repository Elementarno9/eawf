//! Which repository a request is about: the client sends its working
//! directory, and the hub selects the registry entry of the repository
//! that directory lies in, claims it again when its `owner.json` is gone,
//! and opens it.
//!
//! The entry is found as git finds the repository: by its common
//! directory, so the main checkout and every linked worktree select the
//! same entry and a repository nested in another one selects itself. A
//! tree outside git selects the entry whose main checkout is the first
//! folder holding `.ea/` at or above the directory.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use eawf_layout::{Class, DiscoverError, Env, Repo};
use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::ProjectCode;
use eawf_store::format;
use eawf_store::record::WriterInfo;
use eawf_store::registry::{self, Registry};

use crate::ops::repo::{adopt, claim, claimable};
use crate::ownership::{self, Owner};
use crate::registry::{Identity, Refusal, RegistryTask};
use crate::repo_state::RepoState;
use crate::server::Hub;

/// Returns the open repository the client working directory `cwd` lies
/// in, recovering it first when no request has loaded it. A directory in
/// a shadow import of this hub gets the shadow's read-only state.
///
/// `cwd` is the absolute directory the client runs in, carried in the
/// request's own parameters; the hub's own working directory and
/// environment are never consulted.
///
/// # Errors
///
/// Refuses a relative `cwd` with `schema_validation_failed`; a directory
/// in no registered repository with `repo_not_registered`; a repository
/// another instance owns, or whose writer lock another process holds,
/// with `repo_owned_by_instance`; an unreadable `owner.json` with
/// `owner_instance_missing`; and a store recovery refuses, such as
/// `store_format_newer`, with its own code. Answers
/// [`Refusal::Internal`] when git cannot be run or `owner.json` cannot be
/// read or written.
pub async fn repo_for(hub: &Arc<Hub>, cwd: &Path) -> Result<Arc<RepoState>, Refusal> {
    if !cwd.is_absolute() {
        return Err(Refusal::new(
            ErrorCode::SchemaValidationFailed,
            format!("cwd {} is not an absolute path", cwd.display()),
            "send the absolute working directory of the client",
        ));
    }
    // A request from a shadow import is recognised here, before the
    // registry is consulted, as a shadow is never registered.
    if let Some(state) = crate::shadow::resolve(hub, cwd).await? {
        return Ok(state);
    }
    let owned = Arc::clone(hub);
    let dir = cwd.to_path_buf();
    let loaded: Vec<ProjectCode> = hub
        .repos
        .loaded()
        .into_iter()
        .map(|(code, _)| code)
        .collect();
    let (code, repo) = tokio::task::spawn_blocking(move || {
        let selected = select(&owned.registry, &dir, &loaded)?;
        #[cfg(windows)]
        if !loaded.contains(&selected.0) {
            private_roots(&selected.1);
        }
        Ok::<_, Refusal>(selected)
    })
    .await
    .map_err(|error| Refusal::Internal(error.to_string()))??;
    hub.repos.open(&code, &repo).await.map_err(|error| {
        Refusal::Domain(DomainError {
            code: error.code(),
            message: error.to_string(),
            entity_ref: Some(code.as_str().to_owned()),
            guard: None,
            remediation: String::new(),
        })
    })
}

/// Gives the `runtime/` and `cache/` roots of `repo` the owner-only access
/// list, which the folders created below them inherit. A root that cannot
/// take it, such as one on a file system without access lists, is logged
/// and the request still served; `eawf doctor` names it.
#[cfg(windows)]
fn private_roots(repo: &Repo) {
    use eawf_layout::{CacheFile, RuntimeFile};

    for file in [
        repo.runtime_file(RuntimeFile::Owner),
        repo.cache_file(CacheFile::Index),
    ] {
        let made = file.and_then(|file| {
            file.parent()
                .map_or(Ok(()), eawf_platform::windows::acl::make_private)
        });
        if let Err(error) = made {
            tracing::warn!(
                %error,
                repo = %repo.main_root.display(),
                "cannot make the runtime or cache folder owner-only"
            );
        }
    }
}

/// Selects the registry entry `dir` lies in and claims its repository for
/// this instance when nobody owns it and its store format is one this
/// build reads, under the registry task so no removal interleaves. A tree with no entry whose `owner.json` names
/// this instance is registered first. A repository in `loaded` has its writer running
/// in this hub, which holds its writer lock, so a deleted `owner.json` is
/// written again without taking the lock.
fn select(
    task: &RegistryTask,
    dir: &Path,
    loaded: &[ProjectCode],
) -> Result<(ProjectCode, Repo), Refusal> {
    let main_root = match Repo::discover(dir, &Env::default()) {
        Ok(repo) => repo.main_root,
        Err(DiscoverError::NotManaged { .. } | DiscoverError::Bare) => {
            return Err(not_registered(dir));
        }
        Err(error @ (DiscoverError::LinkedWorktree { .. } | DiscoverError::Git { .. })) => {
            return Err(Refusal::internal("cannot locate", dir, error));
        }
    };
    let location = eawf_git::repo::locate(dir)
        .map_err(|error| Refusal::internal("cannot locate", dir, error))?;
    let common_dir = location.map(|location| location.common_dir);
    if entry_code(&task.read()?, common_dir.as_deref(), &main_root)?.is_none() {
        adopt(task, dir)?;
    }
    task.update(|registry| {
        let code = entry_code(registry, common_dir.as_deref(), &main_root)?
            .ok_or_else(|| not_registered(dir))?;
        let repo = Repo {
            main_root: registry.repos[code.as_str()].main_root.clone(),
            class: Class::Managed,
        };
        let owner = ownership::read(&repo).map_err(|error| {
            Refusal::internal("cannot read the owner of", &repo.main_root, error)
        })?;
        let running = loaded.contains(&code);
        if !running && owner == Owner::Unclaimed {
            // The claim writes into `.ea/`, which a store this build cannot
            // read must keep as it is.
            readable(task.identity(), &repo, &code)?;
        }
        if running && owner == Owner::Unclaimed {
            claim(task.identity(), &repo)?;
        } else if let Some(_lock) = claimable(task.identity(), &repo, &code)? {
            claim(task.identity(), &repo)?;
        }
        Ok((code, repo))
    })
}

/// Refuses the store of `repo`, registered as `code`, when its format lies
/// outside what this build reads; only reads the store.
///
/// # Errors
///
/// Refuses a format outside the policy with `store_format_newer`, and a
/// store whose format scan fails with that failure's code; answers
/// [`Refusal::Internal`] when the running version does not parse.
fn readable(identity: &Identity, repo: &Repo, code: &ProjectCode) -> Result<(), Refusal> {
    let this = WriterInfo {
        version: identity.version.parse().map_err(|error| {
            Refusal::internal("cannot name the binary serving", &repo.main_root, error)
        })?,
        instance: identity.instance.clone(),
    };
    format::check_store(repo, code, &this).map_err(|error| {
        Refusal::Domain(DomainError {
            code: error.code(),
            message: error.to_string(),
            entity_ref: Some(code.as_str().to_owned()),
            guard: None,
            remediation: String::new(),
        })
    })
}

/// Returns the code of the entry whose common directory is `common_dir`,
/// compared by `repo_id` so every spelling of one folder matches; outside
/// git, of the entry whose main checkout is `main_root`.
fn entry_code(
    registry: &Registry,
    common_dir: Option<&Path>,
    main_root: &Path,
) -> Result<Option<ProjectCode>, Refusal> {
    let found = match common_dir {
        Some(common_dir) => {
            let id = registry::repo_id(common_dir)
                .map_err(|error| Refusal::internal("cannot identify", common_dir, error))?;
            registry
                .repos
                .values()
                .find(|entry| entry.common_dir.is_some() && entry.repo_id == id)
        }
        None => {
            let real = real_path(main_root);
            registry
                .repos
                .values()
                .find(|entry| entry.common_dir.is_none() && real_path(&entry.main_root) == real)
        }
    };
    Ok(found.map(|entry| entry.code.clone()))
}

/// Returns the final form of `path`, or `path` itself when it cannot be
/// resolved, as for a gone main checkout, which then matches nothing.
fn real_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// The refusal of a directory in no registered repository.
fn not_registered(dir: &Path) -> Refusal {
    Refusal::new(
        ErrorCode::RepoNotRegistered,
        format!("{} is in no repository registered here", dir.display()),
        "run eawf repo add <main checkout>",
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Arc;

    use eawf_layout::{Class, Instance, Repo};
    use eawf_model::error::{ErrorCode, ExitCode};
    use eawf_model::format::FORMAT_WRITE;
    use eawf_model::keys::{ProjectCode, RunKey};
    use eawf_model::status::RunStatus;
    use eawf_model::urn::{EntityKey, Urn, UrnTarget};
    use eawf_store::format::FormatPolicy;
    use eawf_store::log::{Log, NewRecord, SystemClock};
    use eawf_store::record::{Body, RunStatusSet, WriterInfo};
    use eawf_store::registry::{Registry, RepoEntry, repo_id};

    use super::repo_for;
    use crate::index::EntityKind;
    use crate::ops::{Dispatch, TABLES};
    use crate::ownership::{self, Owner};
    use crate::registry::{Identity, REGISTRY_FILE, Refusal, RegistryTask};
    use crate::repo_state::{Repos, Settings};
    use crate::server::Hub;
    use crate::transport::PeerIdentity;

    type TestResult = Result<(), Box<dyn Error>>;

    fn git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if status.success() {
            Ok(())
        } else {
            Err(format!("git {} failed", args.join(" ")).into())
        }
    }

    /// Makes `dir` a managed tree of `code`, inside git when `git_init`.
    fn managed(dir: &Path, code: &str, git_init: bool) -> Result<PathBuf, Box<dyn Error>> {
        fs::create_dir_all(dir.join("sub"))?;
        if git_init {
            git(dir, &["init", "--quiet", "--initial-branch=main"])?;
            git(dir, &["config", "user.name", "eawf fixture"])?;
            git(dir, &["config", "user.email", ""])?;
        }
        let repo = repo_at(dir);
        if let Some(folder) = repo.decisions().parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(repo.decisions(), "")?;
        fs::write(
            repo.config(),
            format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{code}\"\n"),
        )?;
        Ok(fs::canonicalize(dir)?)
    }

    fn repo_at(dir: &Path) -> Repo {
        Repo {
            main_root: dir.to_path_buf(),
            class: Class::Managed,
        }
    }

    fn entry(dir: &Path, code: &str, git: bool) -> Result<RepoEntry, Box<dyn Error>> {
        let common_dir = git.then(|| dir.join(".git"));
        Ok(RepoEntry {
            code: code.parse()?,
            repo_id: repo_id(common_dir.as_deref().unwrap_or(dir))?,
            main_root: dir.to_path_buf(),
            common_dir,
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        })
    }

    /// A hub of instance `test-resolve` in `home` that has registered
    /// `entries`.
    fn hub(home: &Path, entries: Vec<RepoEntry>) -> Result<Arc<Hub>, Box<dyn Error>> {
        Registry {
            repos: entries
                .into_iter()
                .map(|entry| (entry.code.as_str().to_owned(), entry))
                .collect(),
            ..Registry::default()
        }
        .write(&home.join(REGISTRY_FILE))?;
        let instance = Instance::parse("test-resolve")?;
        Ok(Arc::new(Hub {
            owner: PeerIdentity::Uid(0),
            dispatch: Dispatch::new(&TABLES),
            repos: Repos::new(Settings::new(WriterInfo {
                version: env!("CARGO_PKG_VERSION").parse()?,
                instance: instance.clone(),
            })),
            started_at: std::time::SystemTime::now(),
            registry: RegistryTask::load(Identity::running(instance, home.to_path_buf())),
        }))
    }

    fn refused_with(outcome: Result<impl std::fmt::Debug, Refusal>) -> Option<ErrorCode> {
        match outcome {
            Err(Refusal::Domain(error)) => Some(error.code),
            Ok(_) | Err(Refusal::Internal(_)) => None,
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repo_for_selects_by_common_dir_from_main_checkout_worktree_and_nested_repo()
    -> TestResult {
        let root = tempfile::tempdir()?;
        let main = managed(&root.path().join("main"), "ABC", true)?;
        git(&main, &["commit", "--quiet", "--allow-empty", "-m", "root"])?;
        let linked = root.path().join("linked");
        git(
            &main,
            &["worktree", "add", "--quiet", &linked.to_string_lossy()],
        )?;
        let nested = managed(&main.join("nested"), "INNER", true)?;
        let hub = hub(
            &fs::canonicalize(root.path())?,
            vec![entry(&main, "ABC", true)?, entry(&nested, "INNER", true)?],
        )?;

        let from_sub = repo_for(&hub, &main.join("sub")).await;
        assert_eq!(
            from_sub
                .map(|state| state.project().to_string())
                .ok()
                .as_deref(),
            Some("ABC")
        );
        let from_linked = repo_for(&hub, &linked).await;
        assert_eq!(
            from_linked
                .map(|state| state.project().to_string())
                .ok()
                .as_deref(),
            Some("ABC")
        );
        let from_nested = repo_for(&hub, &nested.join("sub")).await;
        assert_eq!(
            from_nested
                .map(|state| state.project().to_string())
                .ok()
                .as_deref(),
            Some("INNER")
        );
        assert!(matches!(
            ownership::read(&repo_at(&main))?,
            Owner::Claimed(record) if record.instance == "test-resolve"
        ));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repo_for_selects_a_tree_outside_git_and_claims_a_missing_owner_file_again()
    -> TestResult {
        let root = tempfile::tempdir()?;
        let plain = managed(&root.path().join("plain"), "PLAIN", false)?;
        let hub = hub(
            &fs::canonicalize(root.path())?,
            vec![entry(&plain, "PLAIN", false)?],
        )?;

        let state = repo_for(&hub, &plain.join("sub"))
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        assert_eq!(state.project().as_str(), "PLAIN");
        let owner_file = repo_at(&plain).runtime_file(eawf_layout::RuntimeFile::Owner)?;
        fs::remove_file(&owner_file)?;
        repo_for(&hub, &plain)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        assert!(owner_file.exists(), "the next request claims it again");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repo_for_refuses_an_unregistered_tree_and_a_relative_cwd() -> TestResult {
        let root = tempfile::tempdir()?;
        let stranger = managed(&root.path().join("stranger"), "NOPE", true)?;
        let unmanaged = root.path().join("unmanaged");
        fs::create_dir_all(&unmanaged)?;
        let hub = hub(&fs::canonicalize(root.path())?, Vec::new())?;

        assert_eq!(
            refused_with(repo_for(&hub, &stranger).await),
            Some(ErrorCode::RepoNotRegistered)
        );
        assert_eq!(
            refused_with(repo_for(&hub, &unmanaged).await),
            Some(ErrorCode::RepoNotRegistered)
        );
        assert_eq!(
            refused_with(repo_for(&hub, Path::new("relative")).await),
            Some(ErrorCode::SchemaValidationFailed)
        );
        assert!(matches!(
            ownership::read(&repo_at(&stranger))?,
            Owner::Unclaimed
        ));
        Ok(())
    }

    /// Sends `method` with `params` to `hub` in process and returns the
    /// answer's `result`.
    async fn call(
        hub: &Arc<Hub>,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, Box<dyn Error>> {
        let frame =
            serde_json::json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        let line = crate::server::answer(hub, frame.to_string().as_bytes())
            .await
            .ok_or("no answer")?;
        let answer: serde_json::Value = serde_json::from_str(&line)?;
        answer
            .get("result")
            .cloned()
            .ok_or_else(|| format!("{answer}").into())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repo_remove_stops_the_open_writer_before_it_takes_the_writer_lock() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = managed(&root.path().join("main"), "ABC", true)?;
        let home = fs::canonicalize(root.path())?;
        let hub = hub(&home, vec![entry(&main, "ABC", true)?])?;
        repo_for(&hub, &main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;

        let removed = call(
            &hub,
            "repo.remove",
            serde_json::json!({ "idempotency_key": "remove", "code": "ABC" }),
        )
        .await?;
        assert_eq!(removed["removed"], true, "{removed}");
        assert!(hub.repos.loaded().is_empty(), "the writer is stopped");
        assert!(matches!(
            ownership::read(&repo_at(&main))?,
            Owner::Unclaimed
        ));
        Ok(())
    }

    /// Installs the instances `test-resolve` and `test-dst` side by side
    /// in `root`, as `instances.json` lists them, and returns the hub home
    /// of `test-resolve`.
    fn installed_pair(root: &Path) -> Result<PathBuf, Box<dyn Error>> {
        let home = root.join("test-resolve");
        let target = root.join("test-dst");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&target)?;
        fs::write(
            target.join("instance.json"),
            serde_json::json!({
                "instance": "test-dst",
                "version": env!("CARGO_PKG_VERSION"),
                "bin_dir": root,
                "store_format": { "read_min": eawf_model::format::FORMAT_READ_MIN, "write": eawf_model::format::FORMAT_WRITE },
                "protocol": 1,
                "installed_at": "2026-01-01T00:00:00Z",
            })
            .to_string(),
        )?;
        fs::write(
            root.join("instances.json"),
            serde_json::json!([{ "name": "test-dst", "hub_home": target }]).to_string(),
        )?;
        Ok(home)
    }

    /// The Run every Run test moves.
    const RUN: &str = "RUN-00000001";

    /// Creates [`RUN`] in the repository at `main` through
    /// `domain.run.create`; it starts QUEUED, which is not terminal.
    async fn live_run(hub: &Arc<Hub>, main: &Path) -> TestResult {
        let project: ProjectCode = "ABC".parse()?;
        let urn = Urn::new(UrnTarget::Entity {
            workspace: project.clone(),
            project: project.clone(),
            repository: project,
            key: EntityKey::Run(RUN.parse::<RunKey>()?),
        })?;
        let created = call(
            hub,
            "domain.run.create",
            serde_json::json!({
                "cwd": main,
                "urn": urn.to_string(),
                "expected_revision": 0,
                "idempotency_key": "create-run",
                "actor": "operator:OP-0001",
                "spec": { "key": RUN },
            }),
        )
        .await?;
        assert_eq!(created["status"], "ok", "{created}");
        Ok(())
    }

    /// Moves [`RUN`] of the repository at `main` along `path` as a session,
    /// each step at the Run's current revision.
    async fn move_run(hub: &Arc<Hub>, main: &Path, path: &[&str]) -> TestResult {
        for to in path {
            let state = repo_for(hub, main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?;
            let runs = state.load_runs().await?;
            let revision = state
                .read(|index| index.revision(EntityKind::Run, RUN, runs))
                .unwrap_or(0);
            drop(state);
            let moved = call(
                hub,
                "domain.transition.apply",
                serde_json::json!({
                    "cwd": main,
                    "entity": { "kind": "run", "key": RUN },
                    "to": to,
                    "expected_revision": revision,
                    "idempotency_key": format!("move-{to}"),
                }),
            )
            .await?;
            assert_eq!(moved["status"], "ok", "{moved}");
        }
        Ok(())
    }

    /// Returns the code, message and exit status of the first refusal of
    /// `answer`.
    fn refused(answer: &serde_json::Value) -> Option<(ErrorCode, String, Option<u8>)> {
        let error = answer.get("errors")?.get(0)?;
        let code: ErrorCode = serde_json::from_value(error["code"].clone()).ok()?;
        let message = error["message"].as_str()?.to_owned();
        Some((code, message, code.exit().map(ExitCode::code)))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repo_remove_refuses_child_scope_active_while_a_run_is_live_then_removes() -> TestResult
    {
        let root = tempfile::tempdir()?;
        let main = managed(&root.path().join("main"), "ABC", true)?;
        let home = fs::canonicalize(root.path())?;
        let hub = hub(&home, vec![entry(&main, "ABC", true)?])?;
        live_run(&hub, &main).await?;
        let remove = serde_json::json!({ "idempotency_key": "remove", "code": "ABC" });

        let blocked = call(&hub, "repo.remove", remove.clone()).await?;
        let (code, message, exit) = refused(&blocked).ok_or(format!("not refused: {blocked}"))?;
        assert_eq!((code, exit), (ErrorCode::ChildScopeActive, Some(3)));
        assert!(message.contains(&format!("{RUN} (QUEUED)")), "{message}");
        assert!(
            Registry::read(&home.join(REGISTRY_FILE))?
                .repos
                .contains_key("ABC")
        );
        assert!(matches!(
            ownership::read(&repo_at(&main))?,
            Owner::Claimed(record) if record.instance == "test-resolve"
        ));

        // A Run left live on disk blocks too once no writer runs: the
        // stream is read when the repository is recovered for the check.
        hub.repos.drain().await;
        let hub = self::hub(&home, vec![entry(&main, "ABC", true)?])?;
        let blocked = call(&hub, "repo.remove", remove.clone()).await?;
        assert_eq!(
            refused(&blocked).map(|(code, ..)| code),
            Some(ErrorCode::ChildScopeActive),
            "{blocked}"
        );

        move_run(&hub, &main, &["RUNNING", "COMPLETED"]).await?;
        let removed = call(&hub, "repo.remove", remove).await?;
        assert_eq!(removed["removed"], true, "{removed}");
        assert!(matches!(
            ownership::read(&repo_at(&main))?,
            Owner::Unclaimed
        ));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repo_handover_refuses_child_scope_active_while_a_run_is_live_then_hands_over()
    -> TestResult {
        let root = tempfile::tempdir()?;
        let root_path = fs::canonicalize(root.path())?;
        let main = managed(&root_path.join("main"), "ABC", true)?;
        let home = installed_pair(&root_path)?;
        let hub = hub(&home, vec![entry(&main, "ABC", true)?])?;
        live_run(&hub, &main).await?;
        let handover = |to: &str| {
            serde_json::json!({
                "idempotency_key": format!("handover-{to}"),
                "code": "ABC",
                "to_instance": to,
            })
        };

        let blocked = call(&hub, "repo.handover", handover("test-dst")).await?;
        let (code, message, exit) = refused(&blocked).ok_or(format!("not refused: {blocked}"))?;
        assert_eq!((code, exit), (ErrorCode::ChildScopeActive, Some(3)));
        assert!(message.contains(RUN), "{message}");
        assert!(matches!(
            ownership::read(&repo_at(&main))?,
            Owner::Claimed(record) if record.instance == "test-resolve"
        ));
        let same = call(&hub, "repo.handover", handover("test-resolve")).await?;
        assert_eq!(
            same["done"], true,
            "a hand-over to the owner waits on no Run: {same}"
        );

        move_run(&hub, &main, &["RUNNING", "FAILED"]).await?;
        let done = call(&hub, "repo.handover", handover("test-dst")).await?;
        assert_eq!(done["done"], true, "{done}");
        assert!(matches!(
            ownership::read(&repo_at(&main))?,
            Owner::Claimed(record) if record.instance == "test-dst"
        ));
        assert!(
            !Registry::read(&home.join(REGISTRY_FILE))?
                .repos
                .contains_key("ABC")
        );
        Ok(())
    }

    /// The bytes of every file in the eawf folder of `root`, by path.
    fn ea_files(root: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
        fn walk(dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) -> TestResult {
            for entry in fs::read_dir(dir)? {
                let path = entry?.path();
                if path.is_dir() {
                    walk(&path, files)?;
                } else {
                    files.insert(path.clone(), fs::read(&path)?);
                }
            }
            Ok(())
        }
        let mut files = BTreeMap::new();
        walk(&root.join(Repo::EA_DIR_REL), &mut files)?;
        Ok(files)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repo_for_refuses_an_unclaimed_tree_of_a_newer_store_format_leaving_ea_untouched()
    -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path().join("main");
        fs::create_dir_all(&dir)?;
        // The store is written before the tree is managed, so its writer
        // finds no older format to upgrade from.
        let newer = FORMAT_WRITE + 1;
        let mut log = Log::with_policy(
            &repo_at(&dir),
            "ABC".parse()?,
            WriterInfo {
                version: "0.2.0".parse()?,
                instance: Instance::parse("dev")?,
            },
            SystemClock,
            FormatPolicy {
                read_min: newer,
                write: newer,
            },
            |_| {},
        )?;
        log.append(NewRecord {
            actor: "hub".to_owned(),
            body: Body::RunStatus(RunStatusSet {
                run: RUN.parse::<RunKey>()?,
                status: RunStatus::Running,
                request: None,
            }),
        })?;
        drop(log);
        let main = managed(&dir, "ABC", true)?;
        let home = fs::canonicalize(root.path())?;
        let hub = hub(&home, vec![entry(&main, "ABC", true)?])?;
        let before = ea_files(&main)?;

        assert_eq!(
            refused_with(repo_for(&hub, &main).await),
            Some(ErrorCode::StoreFormatNewer)
        );
        assert_eq!(
            ErrorCode::StoreFormatNewer.exit().map(ExitCode::code),
            Some(6)
        );
        assert_eq!(
            ea_files(&main)?,
            before,
            "every file of the eawf folder is unchanged"
        );
        assert!(matches!(
            ownership::read(&repo_at(&main))?,
            Owner::Unclaimed
        ));
        assert!(hub.repos.loaded().is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repo_handover_stops_the_open_writer_before_it_takes_the_writer_lock() -> TestResult {
        let root = tempfile::tempdir()?;
        let root_path = fs::canonicalize(root.path())?;
        let main = managed(&root_path.join("main"), "ABC", true)?;
        let home = installed_pair(&root_path)?;
        let hub = hub(&home, vec![entry(&main, "ABC", true)?])?;
        repo_for(&hub, &main)
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;

        let done = call(
            &hub,
            "repo.handover",
            serde_json::json!({ "idempotency_key": "handover", "code": "ABC", "to_instance": "test-dst" }),
        )
        .await?;
        assert_eq!(done["done"], true, "{done}");
        assert!(hub.repos.loaded().is_empty(), "the writer is stopped");
        assert!(matches!(
            ownership::read(&repo_at(&main))?,
            Owner::Claimed(record) if record.instance == "test-dst"
        ));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn repo_for_registers_a_tree_whose_owner_file_names_this_instance() -> TestResult {
        let root = tempfile::tempdir()?;
        let main = managed(&root.path().join("main"), "ABC", true)?;
        let home = fs::canonicalize(root.path())?;
        let hub = hub(&home, Vec::new())?;
        ownership::write(
            &repo_at(&main),
            &hub.registry
                .identity()
                .owner_record()
                .map_err(|refusal| format!("{refusal:?}"))?,
        )?;

        let state = repo_for(&hub, &main.join("sub"))
            .await
            .map_err(|refusal| format!("{refusal:?}"))?;
        assert_eq!(state.project().as_str(), "ABC");
        let registry = Registry::read(&home.join(REGISTRY_FILE))?;
        // The hub registers the main checkout git names, which on Windows
        // lacks the verbatim prefix `fs::canonicalize` gives the fixture.
        assert_eq!(
            registry.repos["ABC"].main_root,
            Repo::without_verbatim_prefix(main)
        );
        Ok(())
    }
}
