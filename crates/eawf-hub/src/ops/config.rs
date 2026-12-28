//! The `config.propose` operation: one change to one key of a
//! configuration layer file, validated against the catalogue and the
//! file's closed model, then applied in place keeping the file's comments
//! and layout, held when it loosens a guarded key, or refused.
//!
//! A held loosening files no question yet: the answer names the hold and
//! leaves the file as it was.
//!
//! Each write holds an operating-system lock on the lock file of the
//! target's folder, so a hub and any other process writing the same
//! layer files take turns, and replaces the file durably: the new text is
//! synced before it is renamed into place and the folder after. Every
//! applied proposal leaves a receipt in the hub home, so a retry of it,
//! after a restart too, answers the first answer again.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read as _, Seek as _, SeekFrom, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eawf_config::catalogue::{CATALOGUE, Guard, Scope, Setting};
use eawf_config::edit::{self, Change, EditError};
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_config::merge;
use eawf_config::verbs;
use eawf_layout::{CommittedWriter, Repo, User, slash};
use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::hub_control::{
    ConfigProposal, ConfigProposeAnswer, ProposalLayer, ProposalOp, ProposeOutcome,
};
use eawf_model::keys::OperatorKey;
use eawf_store::committed;
use eawf_store::record::RequestStamp;
use serde::{Deserialize, Serialize};

use super::domain::Stop;
use super::{Call, Method, Reply, params, result};
use crate::idempotency;
use crate::jsonrpc::RpcError;
use crate::registry::Refusal;
use crate::resolve::repo_for;
use crate::server::Hub;

/// The methods this module serves.
pub const METHODS: &[Method] = &[Method {
    name: "config.propose",
    handler: propose,
}];

/// The user file's name in the instance's configuration folder.
const USER_FILE: &str = "config.toml";

/// The first line of a user or local file the hub creates; those files
/// keep this literal whatever the store format.
const NEW_FILE: &str = "schema_version = \"2.0\"\n";

/// The lines of context around each change in a diff.
const DIFF_CONTEXT: usize = 3;

/// The operation name stamped into each receipt.
const OPERATION: &str = "config.propose";

/// The lock file beside the layer files it guards: in the user
/// configuration folder for the user file, and in the repository's local
/// folder for both the repository and the local file.
const LOCK_FILE: &str = "config.lock";

/// The receipts of applied proposals in the hub home, one JSON line each.
const RECEIPTS_FILE: &str = "config-proposals.jsonl";

/// One applied proposal: its request's stamp and the answer a retry gets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    stamp: RequestStamp,
    answer: ConfigProposeAnswer,
}

/// The file a proposal writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    User,
    Repository,
    Local,
}

/// Where the three layer files of a proposal are, and its receipts.
#[derive(Debug, Clone)]
struct Files {
    user: PathBuf,
    /// The repository's main checkout, when the proposal needs it.
    repo: Option<Repo>,
    receipts: PathBuf,
}

/// One layer file as read: its label and text, `None` when absent.
#[derive(Debug, Clone)]
struct Layer {
    label: String,
    text: Option<String>,
}

/// Serves `config.propose`.
fn propose(call: Call) -> Reply {
    Box::pin(async move {
        let raw = call.params.clone();
        let request: ConfigProposal = params(call.params)?;
        let stamp = idempotency::stamp(OPERATION, &request.idempotency_key, &raw)?;
        let hub = call.hub;
        let Some(setting) = setting(&request.key) else {
            return result(&refused(&request, String::new(), unknown_key(&request.key)));
        };
        let target = match target(&request, setting) {
            Ok(target) => target,
            Err(error) => return result(&refused(&request, String::new(), error)),
        };
        let repo = if target == Target::User && request.project.is_none() {
            None
        } else {
            match repository(&hub, &request.cwd).await {
                Ok(repo) => Some(repo),
                Err(Refusal::Domain(error)) => {
                    return result(&refused(&request, String::new(), error));
                }
                Err(Refusal::Internal(message)) => return Err(RpcError::Internal(message)),
            }
        };
        let user = user_file(&hub)?;
        let receipts = hub.registry.identity().hub_home.join(RECEIPTS_FILE);
        let files = Files {
            user,
            repo,
            receipts,
        };
        let answer = tokio::task::spawn_blocking(move || {
            answer_once(&request, &stamp, setting, target, &files)
        })
        .await
        .map_err(|error| RpcError::Internal(error.to_string()))??;
        result(&answer)
    })
}

/// Returns the catalogue entry of `key`, `<p>` matching either provider.
fn setting(key: &str) -> Option<&'static Setting> {
    CATALOGUE.settings.iter().find(|setting| {
        setting.key.split('.').count() == key.split('.').count()
            && setting
                .key
                .split('.')
                .zip(key.split('.'))
                .all(|(pattern, segment)| {
                    pattern == segment
                        || (pattern == "<p>" && ["claude", "codex"].contains(&segment))
                })
    })
}

/// The refusal of a key the catalogue does not hold, naming the nearest
/// key it does, as `eawf config get` words it.
fn unknown_key(key: &str) -> DomainError {
    match verbs::get(&CATALOGUE, &LayerInputs::default(), &BTreeMap::new(), key).document {
        Err(mut refusal) if !refusal.errors.is_empty() => refusal.errors.remove(0),
        Ok(_) | Err(_) => DomainError {
            code: ErrorCode::SchemaValidationFailed,
            message: format!("{key} is not a configuration key"),
            entity_ref: Some(key.to_owned()),
            guard: None,
            remediation: String::new(),
        },
    }
}

/// Picks the file a proposal writes: `project` and `layer = user` write
/// the user file, `layer = local` the local file, and otherwise a
/// repository key goes to the repository file and every other key to the
/// user file.
fn target(request: &ConfigProposal, setting: &Setting) -> Result<Target, DomainError> {
    match (request.layer, &request.project) {
        (Some(ProposalLayer::Local), Some(project)) => Err(validation(
            &request.key,
            format!("projects.{project} lives in the user file, not the local file"),
            "drop the local layer or the project",
        )),
        (Some(ProposalLayer::User), _) | (None, Some(_)) => Ok(Target::User),
        (Some(ProposalLayer::Local), None) => Ok(Target::Local),
        (None, None) => Ok(match setting.scope {
            Scope::Repo => Target::Repository,
            Scope::User | Scope::Personal | Scope::Guarded => Target::User,
        }),
    }
}

/// Returns the tree the client directory `cwd` resolves to.
async fn repository(hub: &Arc<Hub>, cwd: &Path) -> Result<Repo, Refusal> {
    Ok(repo_for(hub, cwd).await?.repo().clone())
}

/// Returns the user file of the hub's instance.
fn user_file(hub: &Hub) -> Result<PathBuf, RpcError> {
    let user = User::host().map_err(|error| RpcError::Internal(error.to_string()))?;
    Ok(user
        .roots(&hub.registry.identity().instance)
        .config
        .join(USER_FILE))
}

/// Answers the proposal `stamp` names once: a retry of an applied
/// proposal gets its first answer with `replayed` set, a reuse of its key
/// for another request is refused, and any other proposal is decided
/// and, when applied, leaves its receipt.
///
/// The whole call holds the lock of the target's folder, so proposals to
/// one folder, and retries of one proposal, take turns while proposals to
/// other folders proceed; the receipts file is locked only while it is
/// read or appended.
///
/// # Errors
///
/// Returns [`RpcError::Internal`] when the receipts, a lock or a layer
/// file cannot be read or written.
fn answer_once(
    request: &ConfigProposal,
    stamp: &RequestStamp,
    setting: &Setting,
    target: Target,
    files: &Files,
) -> Result<ConfigProposeAnswer, RpcError> {
    let _target = locked(&lock_file(target, files)?)?;
    if let Some(answer) = prior(request, stamp, &files.receipts)? {
        return Ok(answer);
    }
    let answer = decide(request, setting, target, files)?;
    if answer.outcome == ProposeOutcome::Applied && !request.dry_run {
        record(stamp, &answer, &files.receipts)?;
    }
    Ok(answer)
}

/// Returns the answer a receipt in the file at `path` gives the request
/// `stamp` names: its first answer, replayed, or the conflict of a key
/// used for another request; `None` when no receipt holds the key.
fn prior(
    request: &ConfigProposal,
    stamp: &RequestStamp,
    path: &Path,
) -> Result<Option<ConfigProposeAnswer>, RpcError> {
    let mut receipts = locked(path)?;
    let mut text = String::new();
    receipts
        .read_to_string(&mut text)
        .map_err(|error| failed("read", path, &error))?;
    // Each receipt ends with its newline; a last line without one was
    // torn by a crash and recorded nothing.
    for line in text
        .split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n'))
    {
        let receipt: Receipt =
            serde_json::from_str(line).map_err(|error| failed("read", path, &error))?;
        if receipt.stamp.idempotency_key != stamp.idempotency_key {
            continue;
        }
        if receipt.stamp.digest != stamp.digest {
            return Ok(Some(refused(
                request,
                receipt.answer.file,
                DomainError {
                    code: ErrorCode::IdempotencyConflict,
                    message: format!(
                        "idempotency key {} was used for another {OPERATION} request",
                        stamp.idempotency_key
                    ),
                    entity_ref: Some(request.key.clone()),
                    guard: None,
                    remediation: "send a new idempotency key for a new request".to_owned(),
                },
            )));
        }
        return Ok(Some(ConfigProposeAnswer {
            replayed: true,
            ..receipt.answer
        }));
    }
    Ok(None)
}

/// Appends the receipt of the applied `answer` to the file at `path` and
/// syncs it, first cutting a torn last line a crash left, so the new
/// receipt starts a line of its own.
fn record(stamp: &RequestStamp, answer: &ConfigProposeAnswer, path: &Path) -> Result<(), RpcError> {
    let mut receipts = locked(path)?;
    let mut text = Vec::new();
    receipts
        .read_to_end(&mut text)
        .map_err(|error| failed("read", path, &error))?;
    let whole = text
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |end| end + 1);
    if whole < text.len() {
        let whole = u64::try_from(whole).map_err(|error| failed("cut", path, &error))?;
        receipts
            .set_len(whole)
            .map_err(|error| failed("cut", path, &error))?;
    }
    // The cursor stays where the read left it, past the end after a cut,
    // and a write there would leave a gap of NUL bytes.
    receipts
        .seek(SeekFrom::End(0))
        .map_err(|error| failed("seek", path, &error))?;
    let mut line = serde_json::to_string(&Receipt {
        stamp: stamp.clone(),
        answer: answer.clone(),
    })
    .map_err(|error| failed("write", path, &error))?;
    line.push('\n');
    receipts
        .write_all(line.as_bytes())
        .and_then(|()| receipts.sync_data())
        .map_err(|error| failed("write", path, &error))
}

/// Opens the file at `path` for reading and writing, creating it and
/// its folder, and waits for its exclusive lock, which lasts until the
/// returned file is dropped.
///
/// Not in append mode: on Windows an append handle lacks the write-data
/// access that cutting a torn tail needs.
fn locked(path: &Path) -> Result<File, RpcError> {
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder).map_err(|error| failed("create", folder, &error))?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .map_err(|error| failed("open", path, &error))?;
    file.lock().map_err(|error| failed("lock", path, &error))?;
    Ok(file)
}

/// The lock file guarding the file `target` names.
fn lock_file(target: Target, files: &Files) -> Result<PathBuf, RpcError> {
    match target {
        Target::User => Ok(files.user.with_file_name(LOCK_FILE)),
        Target::Repository | Target::Local => Ok(files
            .repo
            .as_ref()
            .ok_or_else(no_repo)?
            .main_root
            .join(Repo::LOCAL_DIR_REL)
            .join(LOCK_FILE)),
    }
}

/// The internal error of a failed file step.
fn failed(what: &str, path: &Path, error: &dyn std::fmt::Display) -> RpcError {
    RpcError::Internal(format!("cannot {what} {}: {error}", path.display()))
}

/// Validates the proposal against the files as they are now and applies,
/// holds or refuses it, writing only when it applies and is no dry run.
/// The caller holds the target's lock.
///
/// # Errors
///
/// Returns [`RpcError::Internal`] when a layer file cannot be read or the
/// target cannot be written.
fn decide(
    request: &ConfigProposal,
    setting: &Setting,
    target: Target,
    files: &Files,
) -> Result<ConfigProposeAnswer, RpcError> {
    let user = read(&files.user, user_label(&files.user))?;
    let (repository, local) = match &files.repo {
        Some(repo) => (
            Some(read(&repo.config(), repo_label(repo, &repo.config()))?),
            Some(read(
                &local_file(repo),
                repo_label(repo, &local_file(repo)),
            )?),
        ),
        None => (None, None),
    };
    let (layer, path) = match target {
        Target::User => (&user, files.user.clone()),
        Target::Repository => (
            repository.as_ref().ok_or_else(no_repo)?,
            files.repo.as_ref().ok_or_else(no_repo)?.config(),
        ),
        Target::Local => (
            local.as_ref().ok_or_else(no_repo)?,
            local_file(files.repo.as_ref().ok_or_else(no_repo)?),
        ),
    };
    let label = layer.label.clone();
    let old = layer.text.clone().unwrap_or_else(|| match target {
        Target::User | Target::Local => NEW_FILE.to_owned(),
        Target::Repository => String::new(),
    });
    let new = match change(request).and_then(|change| {
        edit::apply(&old, &key_path(request), &change)
            .map_err(|error| edit_refusal(request, &label, &error))
    }) {
        Ok(new) => new,
        Err(error) => return Ok(refused(request, label, error)),
    };
    let diff = unified_diff(&label, &old, &new);
    let candidate = |slot: Target, layer: Option<&Layer>| -> Option<(String, String)> {
        if slot == target {
            Some((label.clone(), new.clone()))
        } else {
            layer.and_then(|layer| layer.text.clone().map(|text| (layer.label.clone(), text)))
        }
    };
    let current = |layer: Option<&Layer>| -> Option<(String, String)> {
        layer.and_then(|layer| layer.text.clone().map(|text| (layer.label.clone(), text)))
    };
    let after = [
        candidate(Target::User, Some(&user)),
        candidate(Target::Repository, repository.as_ref()),
        candidate(Target::Local, local.as_ref()),
    ];
    if let Err(error) = load::layers(&CATALOGUE, &inputs(&after)) {
        let mut refusal = refused(request, label, load_refusal(&error));
        refusal.diff = diff;
        return Ok(refusal);
    }
    if setting.guard == Guard::Guarded {
        let before = [
            current(Some(&user)),
            current(repository.as_ref()),
            current(local.as_ref()),
        ];
        // The loosening is judged on the effective value, so a repository
        // value the ratchet holds as looser loosens nothing. A current set
        // of files that does not load has no value to loosen.
        let effective = |slots: &[Option<(String, String)>; 3]| {
            verbs::get(&CATALOGUE, &inputs(slots), &BTreeMap::new(), &request.key)
                .document
                .ok()
                .and_then(|envelope| envelope.result.value)
        };
        let was = effective(&before);
        let will = effective(&after);
        let loosens = match (&was, &will) {
            (Some(was), Some(will)) => merge::loosens(&request.key, was, will),
            // Unsetting the last value of a guarded key lifts its limit.
            (Some(_), None) => true,
            (None, _) => false,
        };
        if loosens {
            return Ok(ConfigProposeAnswer {
                proposal_id: request.idempotency_key.clone(),
                file: label.clone(),
                diff,
                outcome: ProposeOutcome::HeldForQuestion,
                question: None,
                errors: vec![DomainError {
                    code: ErrorCode::GuardedLooseningHeld,
                    message: format!(
                        "{} loosens a guarded key in {label}; it waits for the operator's answer",
                        request.key
                    ),
                    entity_ref: Some(request.key.clone()),
                    guard: None,
                    remediation: "the operator answers the settings question to apply it"
                        .to_owned(),
                }],
                replayed: false,
            });
        }
    }
    if !request.dry_run && new != old {
        match (target, &files.repo) {
            (Target::User, _) => replace(&path, &new)?,
            (Target::Repository, Some(repo)) => committed::write_file(
                repo,
                Path::new(Repo::CONFIG_REL),
                new.as_bytes(),
                Some(&CommittedWriter::config_set()),
            )
            .map_err(|error| failed("write", &path, &error))?,
            (Target::Local, Some(repo)) => {
                committed::write_file(
                    repo,
                    Path::new(Repo::LOCAL_CONFIG_REL),
                    new.as_bytes(),
                    None,
                )
                .map_err(|error| failed("write", &path, &error))?;
            }
            (Target::Repository | Target::Local, None) => return Err(no_repo()),
        }
    }
    Ok(ConfigProposeAnswer {
        proposal_id: request.idempotency_key.clone(),
        file: label,
        diff,
        outcome: ProposeOutcome::Applied,
        question: None,
        errors: Vec::new(),
        replayed: false,
    })
}

/// Returns the operator the user file at `path` names.
///
/// # Errors
///
/// Refuses with `acceptance_resolver_not_operator`, naming the command that
/// writes them, when there is no file or it names no operator, and with the
/// loader's code when it does not load; stops with an internal error when it
/// cannot be read.
pub(super) fn operator(path: &Path) -> Result<OperatorKey, Stop> {
    user_text(path).map(|(_, operator)| operator)
}

/// Sets `key` of the user file at `path` to the plain word `value`, in
/// place under the folder's lock; every other line stays as it was, and a
/// file that holds the value already is not written.
///
/// # Errors
///
/// As [`operator`], and refuses a value the catalogue does not take; stops
/// with an internal error when the file cannot be locked or written, which
/// leaves its old text.
pub(super) fn set_user(path: &Path, key: &str, value: &str) -> Result<(), Stop> {
    let internal = |error: RpcError| {
        let text = error.to_string();
        // The bare message, as the answer names the kind again.
        Stop::Internal(if let RpcError::Internal(message) = error {
            message
        } else {
            text
        })
    };
    let refused = |error: &EditError| {
        Stop::Refused(vec![validation(
            key,
            error.to_string(),
            "correct the file named, then retry",
        )])
    };
    let _lock = locked(&path.with_file_name(LOCK_FILE)).map_err(internal)?;
    let (old, _) = user_text(path)?;
    let literal = edit::literal(&edit::set_literal(&CATALOGUE, key, value))
        .map_err(|error| refused(&error))?;
    let path_of_key: Vec<&str> = key.split('.').collect();
    let new =
        edit::apply(&old, &path_of_key, &Change::Set(literal)).map_err(|error| refused(&error))?;
    loaded(path, &new)?;
    if new == old {
        return Ok(());
    }
    replace(path, &new).map_err(internal)
}

/// Returns the text of the user file at `path` and the operator it names,
/// as [`operator`] refuses them.
fn user_text(path: &Path) -> Result<(String, OperatorKey), Stop> {
    let text = match fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => {
            return Err(Stop::Internal(format!(
                "cannot read {}: {error}",
                path.display()
            )));
        }
    };
    let operator = match &text {
        Some(text) => loaded(path, text)?,
        None => None,
    };
    match (text, operator) {
        (Some(text), Some(operator)) => Ok((text, operator)),
        (text, _) => Err(Stop::Refused(vec![DomainError {
            code: ErrorCode::AcceptanceResolverNotOperator,
            message: match text {
                Some(_) => format!("{} names no operator.principal", user_label(path)),
                None => format!("there is no user file {}", user_label(path)),
            },
            entity_ref: Some("operator.principal".to_owned()),
            guard: None,
            remediation: "write it first: eawf setup --answer config=create".to_owned(),
        }])),
    }
}

/// Loads `text` as the user file at `path` and returns the operator it
/// names, if any.
///
/// # Errors
///
/// Refuses with the loader's code text it does not take.
fn loaded(path: &Path, text: &str) -> Result<Option<OperatorKey>, Stop> {
    let user = Some((user_label(path), text.to_owned()));
    let layers = load::layers(&CATALOGUE, &inputs(&[user, None, None]))
        .map_err(|error| Stop::Refused(vec![load_refusal(&error)]))?;
    Ok(layers
        .user
        .and_then(|user| user.model.operator)
        .and_then(|operator| operator.principal))
}

/// The change `request` asks for, its value parsed as a TOML literal.
fn change(request: &ConfigProposal) -> Result<Change, DomainError> {
    let value = |op: &str| -> Result<_, DomainError> {
        let text = request.value.as_deref().ok_or_else(|| {
            validation(
                &request.key,
                format!("{op} of {} needs a value", request.key),
                "give the value as a TOML literal",
            )
        })?;
        edit::literal(text).map_err(|error| {
            validation(
                &request.key,
                error.to_string(),
                "give the value as a TOML literal, such as 3, \"ask\" or [\"a\"]",
            )
        })
    };
    match request.op {
        ProposalOp::Set => value("set").map(Change::Set),
        ProposalOp::Add => value("add").map(Change::Add),
        ProposalOp::Remove => value("remove").map(Change::Remove),
        ProposalOp::Unset if request.value.is_some() => Err(validation(
            &request.key,
            format!("unset of {} takes no value", request.key),
            "drop the value",
        )),
        ProposalOp::Unset => Ok(Change::Unset),
    }
}

/// The key's path in its file: under `projects.<CODE>` for a project.
fn key_path(request: &ConfigProposal) -> Vec<&str> {
    let mut path = Vec::new();
    if let Some(project) = &request.project {
        path.extend(["projects", project.as_str()]);
    }
    path.extend(request.key.split('.'));
    path
}

/// Builds the layer inputs of the files in `slots`: user, repository,
/// local.
fn inputs(slots: &[Option<(String, String)>; 3]) -> LayerInputs<'_> {
    fn text(slot: &Option<(String, String)>) -> Option<LayerText<'_>> {
        slot.as_ref().map(|(file, text)| LayerText {
            file: file.as_str(),
            text: text.as_str(),
        })
    }
    LayerInputs {
        user: text(&slots[0]),
        repository: text(&slots[1]),
        local: text(&slots[2]),
    }
}

/// Reads the layer file at `path`, labelled `label`; an absent file has
/// no text.
fn read(path: &Path, label: String) -> Result<Layer, RpcError> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Layer {
            label,
            text: Some(text),
        }),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(Layer { label, text: None }),
        Err(error) => Err(RpcError::Internal(format!(
            "cannot read {}: {error}",
            path.display()
        ))),
    }
}

/// Replaces the user file at `path` with `text` as the store replaces a
/// repository file: a sibling temporary file is written and synced, then
/// renamed over `path`, then the folder is synced so the new entry lasts.
/// The temporary file is removed when a step fails.
///
/// On Windows the folder, the user configuration root, gets the owner-only
/// access list on every write: the proposal's lock file has created it
/// already, and the lock's folder may also be `.ea/local/`, which keeps
/// the parent's entries.
fn replace(path: &Path, text: &str) -> Result<(), RpcError> {
    let folder = path.parent().unwrap_or(path);
    fs::create_dir_all(folder).map_err(|error| failed("create", folder, &error))?;
    #[cfg(windows)]
    eawf_platform::windows::acl::make_private(folder)
        .map_err(|error| failed("make private", folder, &error))?;
    let mut staged = path.as_os_str().to_owned();
    staged.push(".eawf-new");
    let staged = PathBuf::from(staged);
    let written = File::create(&staged)
        .and_then(|mut file| {
            file.write_all(text.as_bytes())
                .and_then(|()| file.sync_all())
        })
        .and_then(|()| fs::rename(&staged, path));
    if let Err(error) = written {
        // Best effort: the write's own error is the one reported.
        let _ = fs::remove_file(&staged);
        return Err(failed("write", path, &error));
    }
    sync_folder(folder).map_err(|error| failed("sync", folder, &error))
}

/// Syncs the folder `dir`, so the entry of a file renamed into it lasts.
#[cfg(unix)]
fn sync_folder(dir: &Path) -> std::io::Result<()> {
    File::open(dir)?.sync_all()
}

/// Does nothing: std cannot open a folder for a sync on this platform.
#[cfg(not(unix))]
fn sync_folder(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// The local file of `repo`.
fn local_file(repo: &Repo) -> PathBuf {
    repo.main_root.join(Repo::LOCAL_CONFIG_REL)
}

/// Labels a repository file by its path below the main checkout, with
/// `/` separators on every platform.
fn repo_label(repo: &Repo, path: &Path) -> String {
    path.strip_prefix(&repo.main_root)
        .ok()
        .and_then(|below| slash(below).ok())
        .unwrap_or_else(|| path.display().to_string())
}

/// Labels the user file under `~`, with `/` separators, when it lies
/// below the home folder.
fn user_label(path: &Path) -> String {
    std::env::home_dir()
        .and_then(|home| slash(path.strip_prefix(home).ok()?).ok())
        .map_or_else(|| path.display().to_string(), |below| format!("~/{below}"))
}

fn no_repo() -> RpcError {
    RpcError::Internal("a repository proposal resolved no repository".to_owned())
}

/// A schema validation refusal about `key`.
fn validation(key: &str, message: String, remediation: &str) -> DomainError {
    DomainError {
        code: ErrorCode::SchemaValidationFailed,
        message,
        entity_ref: Some(key.to_owned()),
        guard: None,
        remediation: remediation.to_owned(),
    }
}

/// The refusal of an edit the file cannot take.
fn edit_refusal(request: &ConfigProposal, label: &str, error: &EditError) -> DomainError {
    let code = match error {
        EditError::NotSet { .. } => ErrorCode::UsageError,
        EditError::Literal { .. } | EditError::Parse { .. } | EditError::WrongKind { .. } => {
            ErrorCode::SchemaValidationFailed
        }
    };
    DomainError {
        code,
        message: format!("{label}: {error}"),
        entity_ref: Some(request.key.clone()),
        guard: None,
        remediation: String::new(),
    }
}

/// The refusal of a candidate file that does not load.
fn load_refusal(error: &load::LoadError) -> DomainError {
    DomainError {
        code: error.code(),
        message: error.to_string(),
        entity_ref: None,
        guard: None,
        remediation: "run eawf config check to list every finding".to_owned(),
    }
}

/// The answer of a refused proposal.
fn refused(request: &ConfigProposal, file: String, error: DomainError) -> ConfigProposeAnswer {
    ConfigProposeAnswer {
        proposal_id: request.idempotency_key.clone(),
        file,
        diff: String::new(),
        outcome: ProposeOutcome::Refused,
        question: None,
        errors: vec![error],
        replayed: false,
    }
}

/// Renders the unified diff of `old` and `new`, both texts of the file
/// labelled `label`, as one hunk around the changed lines; empty when
/// they are equal.
fn unified_diff(label: &str, old: &str, new: &str) -> String {
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let prefix = old.iter().zip(&new).take_while(|(a, b)| a == b).count();
    let suffix = old[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    if prefix == old.len() && prefix == new.len() {
        return String::new();
    }
    let start = prefix.saturating_sub(DIFF_CONTEXT);
    let old_end = (old.len() - suffix + DIFF_CONTEXT).min(old.len());
    let new_end = (new.len() - suffix + DIFF_CONTEXT).min(new.len());
    let mut diff = format!("--- {label}\n+++ {label}\n");
    let range = |from: usize, to: usize| {
        if to == from {
            format!("{from},0")
        } else {
            format!("{},{}", from + 1, to - from)
        }
    };
    diff.push_str(&format!(
        "@@ -{} +{} @@\n",
        range(start, old_end),
        range(start, new_end)
    ));
    for line in &old[start..prefix] {
        diff.push_str(&format!(" {line}\n"));
    }
    for line in &old[prefix..old.len() - suffix] {
        diff.push_str(&format!("-{line}\n"));
    }
    for line in &new[prefix..new.len() - suffix] {
        diff.push_str(&format!("+{line}\n"));
    }
    for line in &old[old.len() - suffix..old_end] {
        diff.push_str(&format!(" {line}\n"));
    }
    diff
}
