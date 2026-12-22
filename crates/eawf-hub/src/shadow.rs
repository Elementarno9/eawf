//! Shadow imports served as read-only registrations.
//!
//! A shadow import is a converted tree under `<hub home>/shadow/<CODE>/`
//! that no registry entry names. A request whose client directory lies in
//! one is served from an entity index built in memory from that folder:
//! the folder is read, never written, so no `owner.json`, no writer lock,
//! no writer, no cut of a torn tail and no status snapshot. Every
//! operation the operation index marks mutating is refused before its
//! handler runs, no registration is made or moved onto the folder, and a
//! store format this binary cannot read is refused before the index is
//! built. A registration lives only in memory, beside any
//! registered clone of the same project code, and is dropped once its
//! folder is gone or it goes unrequested as long as an idle writer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use eawf_layout::{Class, Repo};
use eawf_model::error::{DomainError, ErrorCode, RefusedStatus};
use eawf_model::keys::ProjectCode;
use eawf_model::operations::OPERATIONS;
use eawf_store::error::StoreError;
use eawf_store::import::shadow::ShadowFolders;
use eawf_store::record::WriterInfo;
use eawf_store::{committed, format};
use serde_json::Value;

use crate::index::Index;
use crate::jsonrpc::RpcError;
use crate::ops::{Call, result};
use crate::registry::{Identity, Refusal, Refused};
use crate::repo_state::RepoState;
use crate::server::Hub;

/// The shadow registrations of one hub, keyed by shadow folder.
#[derive(Debug, Default)]
pub struct Shadows {
    entries: Mutex<HashMap<PathBuf, Entry>>,
}

/// One shadow registration.
#[derive(Debug)]
struct Entry {
    state: Arc<RepoState>,
    last_request: Instant,
}

/// The shadow import a client directory lies in.
#[derive(Debug)]
struct Shadow {
    code: ProjectCode,
    folder: PathBuf,
}

impl Shadows {
    /// Drops every registration unrequested for `idle_drop` before `now`
    /// and every one whose folder is gone. A request holding a dropped
    /// state keeps it until it answers.
    pub(crate) fn sweep(&self, now: Instant, idle_drop: Duration) {
        self.lock().retain(|folder, entry| {
            now.duration_since(entry.last_request) < idle_drop && folder.is_dir()
        });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Entry>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns the registration of the shadow import `cwd` lies in,
    /// building it on the first request, after dropping each registration
    /// whose folder is gone. Runs on the blocking pool: it reads the
    /// filesystem.
    fn serve(&self, identity: &Identity, cwd: &Path) -> Result<Option<Arc<RepoState>>, Refusal> {
        self.lock().retain(|folder, _| folder.is_dir());
        let Some(shadow) = recognise(&identity.hub_home, cwd) else {
            return Ok(None);
        };
        if let Some(entry) = self.lock().get_mut(&shadow.folder) {
            entry.last_request = Instant::now();
            return Ok(Some(Arc::clone(&entry.state)));
        }
        let index = load(&shadow, identity)?;
        let built = Arc::new(RepoState::read_only(
            shadow.code,
            managed(&shadow.folder),
            index,
        ));
        // A request racing this one may have built the same folder; the
        // first registration stays, so every request shares one state.
        let mut entries = self.lock();
        let entry = entries.entry(shadow.folder).or_insert(Entry {
            state: built,
            last_request: Instant::now(),
        });
        entry.last_request = Instant::now();
        Ok(Some(Arc::clone(&entry.state)))
    }
}

/// Returns the registration of the shadow import the client directory
/// `cwd` lies in, or `None` for a directory in no shadow import of this
/// hub, which the registry then resolves.
///
/// A directory is in a shadow import when the nearest folder at or above
/// it holding the state folder is a direct child of the shadow folder of
/// this hub's own home, compared as spelled. The `repo` a request names
/// plays no part.
///
/// # Errors
///
/// Refuses with the store's code, such as `store_chain_broken`, when the
/// shadow's seals, Decision file or `state` stream cannot be read; a torn
/// last line of the stream is skipped, not refused. Answers
/// [`Refusal::Internal`] when the blocking task does not finish.
pub async fn resolve(hub: &Arc<Hub>, cwd: &Path) -> Result<Option<Arc<RepoState>>, Refusal> {
    let hub_home = &hub.registry.identity().hub_home;
    if !cwd.starts_with(hub_home) && hub.repos.shadows().lock().is_empty() {
        return Ok(None);
    }
    let owned = Arc::clone(hub);
    let dir = cwd.to_path_buf();
    tokio::task::spawn_blocking(move || {
        owned.repos.shadows().serve(owned.registry.identity(), &dir)
    })
    .await
    .map_err(|error| Refusal::Internal(error.to_string()))?
}

/// Refuses `method` before its handler runs when the operation index marks
/// it mutating and the `cwd` of its parameters lies in a shadow import of
/// this hub.
///
/// Returns the refused envelope with `repo_not_registered`, exit 1, naming
/// the shadow's code and folder, or `None` for a call the handler takes.
///
/// # Errors
///
/// Returns [`RpcError::Internal`] when the blocking task does not finish.
pub async fn refuse_mutation(method: &str, call: &Call) -> Result<Option<Value>, RpcError> {
    let mutating = OPERATIONS
        .iter()
        .any(|operation| operation.name == method && operation.mutating);
    let Some(cwd) = call.params.get("cwd").and_then(Value::as_str) else {
        return Ok(None);
    };
    let hub_home = &call.hub.registry.identity().hub_home;
    if !mutating || !Path::new(cwd).starts_with(hub_home) {
        return Ok(None);
    }
    let hub_home = hub_home.clone();
    let cwd = PathBuf::from(cwd);
    let found = tokio::task::spawn_blocking(move || recognise(&hub_home, &cwd))
        .await
        .map_err(|error| RpcError::Internal(error.to_string()))?;
    let Some(shadow) = found else {
        return Ok(None);
    };
    result(&Refused {
        status: RefusedStatus::Refused,
        operation: method.to_owned(),
        errors: vec![read_only(shadow.code.as_str(), &shadow.folder)],
    })
    .map(Some)
}

/// Refuses to register, or move a registration onto, the tree whose main
/// checkout is `main_root` when it is a shadow folder of the hub home
/// `hub_home`: a shadow is never registered and nothing writes into it.
///
/// # Errors
///
/// Refuses a shadow folder with `repo_not_registered`, exit 1, naming its
/// code and folder, before anything is written.
pub(crate) fn refuse_registration(hub_home: &Path, main_root: &Path) -> Result<(), Refusal> {
    match shadow_name(hub_home, main_root) {
        Some(name) => Err(Refusal::Domain(read_only(name, main_root))),
        None => Ok(()),
    }
}

/// The refusal of a write to the shadow import of `code` at `folder`.
fn read_only(code: &str, folder: &Path) -> DomainError {
    DomainError {
        code: ErrorCode::RepoNotRegistered,
        message: format!(
            "{code} at {} is a shadow import; it answers reads only",
            folder.display()
        ),
        entity_ref: Some(code.to_owned()),
        guard: None,
        remediation: "run it in the registered clone".to_owned(),
    }
}

/// Returns whether `state` serves a shadow import of `hub`, judged by its
/// folder as a request from it is.
#[must_use]
pub fn serves(hub: &Hub, state: &RepoState) -> bool {
    shadow_name(&hub.registry.identity().hub_home, &state.repo().main_root).is_some()
}

/// Returns the shadow import of the hub home `hub_home` that `cwd` lies
/// in, found as a git-less tree is: the nearest folder at or above `cwd`
/// holding the state folder is its root, which must be a shadow folder.
fn recognise(hub_home: &Path, cwd: &Path) -> Option<Shadow> {
    let root = cwd
        .ancestors()
        .find(|dir| managed(dir).config().parent().is_some_and(Path::is_dir))?;
    let name = shadow_name(hub_home, root)?;
    Some(Shadow {
        code: name.parse().ok()?,
        folder: root.to_path_buf(),
    })
}

/// Returns the name of `root` when it is the importer's shadow folder,
/// under `hub_home`, of the project code it is named after.
fn shadow_name<'a>(hub_home: &Path, root: &'a Path) -> Option<&'a str> {
    let name = root.file_name()?.to_str()?;
    (ShadowFolders::new(hub_home, name).live == root).then_some(name)
}

/// Names the tree at `root`.
fn managed(root: &Path) -> Repo {
    Repo {
        main_root: root.to_path_buf(),
        class: Class::Managed,
    }
}

/// Builds the entity index of `shadow` without writing, as the binary of
/// `identity`: refuses a store format it cannot read, then replays the
/// `state` stream, skipping a torn last line, and loads the seals and the
/// Decision file.
fn load(shadow: &Shadow, identity: &Identity) -> Result<Index, Refusal> {
    let refused = |error: StoreError| {
        Refusal::Domain(DomainError {
            code: error.code(),
            message: error.to_string(),
            entity_ref: Some(shadow.code.as_str().to_owned()),
            guard: None,
            remediation: String::new(),
        })
    };
    let repo = managed(&shadow.folder);
    let this = WriterInfo {
        version: identity.version.parse().map_err(|error| {
            Refusal::internal("cannot name the binary serving", &shadow.folder, error)
        })?,
        instance: identity.instance.clone(),
    };
    format::check_store(&repo, &shadow.code, &this).map_err(refused)?;
    let mut index = Index::default();
    // The stream is read one line at a time and each record moves into
    // the index, so neither the stream nor a copy of its records is held
    // beside the index built from it.
    let committed = committed::replay(&repo, |record| index.apply(record)).map_err(refused)?;
    index.load_committed(committed.seals, committed.decisions);
    Ok(index)
}
