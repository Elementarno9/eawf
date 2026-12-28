//! The hub call of a verb: the repository the command runs in and its
//! layered configuration, the hub endpoint of the selected instance, one
//! connection, and the outcome printed in the output envelope or the
//! error format.

use std::collections::hash_map::RandomState;
use std::ffi::OsString;
use std::fs;
use std::hash::{BuildHasher as _, Hasher as _};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_cli::client::{Client, ClientError};
use eawf_cli::decode::Answer;
use eawf_cli::output::{self, Mode};
use eawf_config::catalogue::CATALOGUE;
use eawf_config::load::{LayerInputs, LayerText, Layers, layers};
use eawf_layout::{DiscoverError, Env, INSTANCE_FILE, Instance, Repo, User, UserRoots};
use eawf_model::domain::{CreateRequest, EditFields, EditRequest, EditTarget, MutationResult};
use eawf_model::entity_read::{EntityGroup, EntityListParams, EntityShowParams};
use eawf_model::error::{DomainError, ErrorCode, ExitCode, RefusalEnvelope, render_json};
use eawf_model::keys::ProjectCode;
use eawf_model::projection::{ERROR_OUTPUT_FACT, RouteReadParams};
use eawf_model::protocol::HubExecutable;
use eawf_model::question::{Gate, Question, QuestionStatus};
use eawf_model::question_read::{OpenedSet, QuestionView};
use eawf_model::status::{EntityRef, Status, TransitionRequest};
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use serde::Serialize;
use serde_json::Value;

use crate::usage::{self, Failure, UsageError};
use crate::verbs::Invocation;

/// The variable that names the main checkout before `-w` and the cwd.
const ROOT_VAR: &str = "EAWF_ROOT";

/// The flag of every mutating verb.
#[derive(Debug, clap::Args)]
pub struct Retry {
    /// The idempotency key to send, to retry an earlier call; a fresh key when absent.
    #[arg(long, value_name = "key")]
    pub idempotency_key: Option<String>,
}

/// Returns the print mode `invocation` asks for.
const fn mode(invocation: &Invocation) -> Mode {
    if invocation.json {
        Mode::Json
    } else {
        Mode::Text
    }
}

/// Finds the repository the command runs in and loads its configuration
/// files. The main checkout is, first match wins: the one `EAWF_ROOT`
/// names, the checkout `-w` names, else the one the working directory
/// lies in.
///
/// # Errors
///
/// Prints the refusal and returns [`Failure::Exit`] with exit 1 when the
/// named directory lies in a linked worktree, the repository is bare, its
/// main checkout holds no `.ea/` or git fails; the failures of
/// [`config_layers`]. An unreadable working directory is refused like a
/// git failure.
pub fn repository(invocation: &Invocation) -> Result<Repo, Failure> {
    let repo = discover(invocation).map_err(|error| {
        let remediation = match &error {
            DiscoverError::NotManaged { .. } => "run eawf init",
            DiscoverError::LinkedWorktree { .. }
            | DiscoverError::Bare
            | DiscoverError::Git { .. } => "",
        };
        refuse(
            invocation,
            vec![refusal(
                ErrorCode::RepoNotRegistered,
                error.to_string(),
                None,
                remediation,
            )],
        )
    })?;
    config_layers(invocation, &repo)?;
    Ok(repo)
}

/// Finds the main checkout from [`repo_home`]'s order, printing nothing
/// and loading no configuration file: `EAWF_ROOT`, then the checkout `-w`
/// names, both with the named directory's resolution and its
/// linked-worktree refusal, else the working directory's repository.
///
/// # Errors
///
/// Returns the [`DiscoverError`] of `Repo::discover`; an unreadable
/// working directory is a [`DiscoverError::Git`].
pub fn discover(invocation: &Invocation) -> Result<Repo, DiscoverError> {
    let cwd = std::env::current_dir().map_err(|error| DiscoverError::Git {
        detail: format!("cannot read the working directory: {error}"),
    })?;
    Repo::discover(&cwd, &discovery_env(invocation))
}

/// Returns the directory the repository is looked up from, absolute and
/// undiscovered: `EAWF_ROOT` when set and not empty, then the checkout
/// `-w` names, then the working directory; a relative name is taken from
/// the working directory.
///
/// # Errors
///
/// Returns a defect when the working directory cannot be read.
pub fn repo_home(invocation: &Invocation) -> Result<PathBuf, Failure> {
    let cwd = std::env::current_dir()
        .map_err(|error| Failure::Defect(format!("cannot read the working directory: {error}")))?;
    let root = std::env::var_os(ROOT_VAR).filter(|value| !value.is_empty());
    Ok(home_of(&cwd, root, invocation.workspace.as_deref()))
}

/// Returns `root`, else `workspace`, else `cwd`, each joined to `cwd`.
fn home_of(cwd: &Path, root: Option<OsString>, workspace: Option<&str>) -> PathBuf {
    match (root, workspace) {
        (Some(root), _) => cwd.join(root),
        (None, Some(workspace)) => cwd.join(workspace),
        (None, None) => cwd.to_path_buf(),
    }
}

/// Returns the process environment with `-w` as `EAWF_ROOT` when the
/// variable is unset or empty, so the checkout `-w` names gets the
/// variable's resolution and its linked-worktree refusal.
fn discovery_env(invocation: &Invocation) -> Env {
    let root_set = std::env::var_os(ROOT_VAR).is_some_and(|value| !value.is_empty());
    let workspace = invocation
        .workspace
        .as_ref()
        .filter(|_| !root_set)
        .map(|dir| (OsString::from(ROOT_VAR), OsString::from(dir)));
    std::env::vars_os().chain(workspace).collect()
}

/// Loads the repository file and the local file of `repo` under their
/// closed schemas; a file that does not exist loads as absent.
///
/// # Errors
///
/// Prints the refusal and returns [`Failure::Exit`] with exit 2 when a
/// file fails its load, such as `config_layer_refused` for a key its
/// layer may not set; returns a defect when a file exists but cannot be
/// read.
pub fn config_layers(invocation: &Invocation, repo: &Repo) -> Result<Layers, Failure> {
    let read = |path: PathBuf| match fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Failure::Defect(format!("{}: {error}", path.display()))),
    };
    let repository = read(repo.config())?;
    let local = read(repo.main_root.join(Repo::LOCAL_CONFIG_REL))?;
    let inputs = LayerInputs {
        user: None,
        repository: repository.as_deref().map(|text| LayerText {
            file: Repo::CONFIG_REL,
            text,
        }),
        local: local.as_deref().map(|text| LayerText {
            file: Repo::LOCAL_CONFIG_REL,
            text,
        }),
    };
    layers(&CATALOGUE, &inputs).map_err(|error| {
        refuse(
            invocation,
            vec![refusal(
                error.code(),
                error.to_string(),
                None,
                "correct the file and run the command again",
            )],
        )
    })
}

/// Returns the project code the repository file of `repo` names.
///
/// # Errors
///
/// Prints the refusal and returns [`Failure::Exit`] with exit 2 when the
/// repository file is absent, and the failures of [`config_layers`].
pub fn project_code(invocation: &Invocation, repo: &Repo) -> Result<ProjectCode, Failure> {
    match config_layers(invocation, repo)?.repository {
        Some(file) => Ok(file.model.project.code),
        None => Err(refuse(
            invocation,
            vec![refusal(
                ErrorCode::SchemaValidationFailed,
                format!("{} does not exist", Repo::CONFIG_REL),
                Some(Repo::CONFIG_REL.to_owned()),
                "run eawf init",
            )],
        )),
    }
}

/// Returns a refusal item with `code`, no guard, and `remediation` as the
/// next step; an empty `remediation` prints no hint.
pub fn refusal(
    code: ErrorCode,
    message: String,
    entity_ref: Option<String>,
    remediation: &str,
) -> DomainError {
    DomainError {
        code,
        message,
        entity_ref,
        guard: None,
        remediation: remediation.to_owned(),
    }
}

/// Prints a refusal the command itself found, with no hub answer behind
/// it, in the error format of `invocation`, and returns the failure that
/// exits with the status of the first code.
pub fn refuse(invocation: &Invocation, errors: Vec<DomainError>) -> Failure {
    let exit = errors
        .first()
        .and_then(|first| first.code.exit())
        .unwrap_or(ExitCode::InternalError);
    print_refusal(invocation, exit, errors, None)
}

/// Prints a failure no code of the closed set names, with an empty
/// `errors[]` and `message` as the envelope's `message` in JSON mode and
/// as the `error:` line in text mode, and returns the failure that exits
/// with `exit`.
pub fn refuse_exit(invocation: &Invocation, exit: ExitCode, message: &str) -> Failure {
    print_refusal(invocation, exit, Vec::new(), Some(message.to_owned()))
}

/// Prints the refusal envelope of `errors`, or of the code-less cause
/// `message`, on the process streams and returns the failure that exits
/// with `exit`.
fn print_refusal(
    invocation: &Invocation,
    exit: ExitCode,
    errors: Vec<DomainError>,
    message: Option<String>,
) -> Failure {
    let envelope = RefusalEnvelope {
        operation: invocation.verb.clone(),
        exit,
        errors,
        message,
        correlation_id: None,
    };
    // A closed stdout or stderr leaves nothing to report to.
    let _ = write_refusal(
        invocation.json,
        &envelope,
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    );
    Failure::Exit(exit)
}

/// Writes `envelope` as one JSON document on `stdout` when `json`, else
/// its error lines on `stderr`: its `message` as the cause when it has
/// one, each error with its hint, then the exit line.
fn write_refusal(
    json: bool,
    envelope: &RefusalEnvelope,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> io::Result<()> {
    if json {
        let text = render_json(envelope).map_err(io::Error::other)?;
        return writeln!(stdout, "{text}");
    }
    if let Some(message) = &envelope.message {
        writeln!(stderr, "error: {message}")?;
    }
    for error in &envelope.errors {
        writeln!(stderr, "error: {}", error.message)?;
        if !error.remediation.is_empty() {
            writeln!(stderr, "hint: {}", error.remediation)?;
        }
    }
    let exit = envelope.exit;
    writeln!(stderr, "exit_code: {} ({})", exit.code(), exit.name())
}

/// Returns `given`, else a fresh key of the verb's words and 16 random
/// hex digits, so a mutating verb always sends one.
pub fn idempotency_key(invocation: &Invocation, given: Option<String>) -> String {
    given.unwrap_or_else(|| {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u32(std::process::id());
        if let Ok(since) = SystemTime::now().duration_since(UNIX_EPOCH) {
            hasher.write_u128(since.as_nanos());
        }
        format!(
            "{}-{:016x}",
            invocation.verb.replace(' ', "-"),
            hasher.finish()
        )
    })
}

/// Parses `word` as a key of `group`.
///
/// # Errors
///
/// Returns a usage error naming the word when it is not such a key.
pub fn key<T: FromStr>(word: &str, group: EntityGroup) -> Result<T, Failure> {
    word.parse().map_err(|_| {
        UsageError {
            message: format!("{word} is not a {} key", group.as_str()),
            entity_ref: Some(word.to_owned()),
            remediation: format!("list the keys with eawf {} list", group.as_str()),
        }
        .into()
    })
}

/// Parses `word` as the target status of a transition.
///
/// # Errors
///
/// Returns a usage error listing the valid statuses when it is none.
pub fn status(word: &str) -> Result<Status, Failure> {
    Status::ALL
        .iter()
        .copied()
        .find(|status| status.as_str() == word)
        .ok_or_else(|| {
            UsageError {
                message: format!("{word} is not a status"),
                entity_ref: Some(word.to_owned()),
                remediation: usage::valid_values(Status::ALL.iter().map(|status| status.as_str())),
            }
            .into()
        })
}

/// Moves the record `key` of `group` to the status `to` by
/// `domain.transition.apply`, at the revision the hub answers for it.
///
/// # Errors
///
/// Returns the usage error of an unknown status, and the failures of
/// [`repository`], [`Hub::connect`], [`Hub::revision`] and [`Hub::finish`].
pub fn transition(
    invocation: &Invocation,
    group: EntityGroup,
    entity: EntityRef,
    to: &str,
    retry: Retry,
) -> Result<(), Failure> {
    let to = status(to)?;
    let repo = repository(invocation)?;
    let key = match &entity {
        EntityRef::Track(key) => key.to_string(),
        EntityRef::Milestone(key) => key.to_string(),
        EntityRef::Batch(key) => key.to_string(),
        EntityRef::Task(key) => key.to_string(),
        EntityRef::Run(key) => key.to_string(),
    };
    let mut hub = Hub::connect(invocation)?;
    let expected_revision = hub.revision(&repo, group, &key)?;
    let request = TransitionRequest {
        cwd: repo.main_root,
        entity,
        to,
        reason: None,
        expected_revision,
        idempotency_key: idempotency_key(invocation, retry.idempotency_key),
    };
    hub.finish("domain.transition.apply", &request, receipt_text)
}

/// Sets `fields` of the Milestone or Track `target` by `domain.edit`, at
/// the revision the hub answers for it.
///
/// # Errors
///
/// Returns the failures of [`repository`], [`Hub::connect`],
/// [`Hub::revision`] and [`Hub::finish`].
pub fn edit(
    invocation: &Invocation,
    target: EditTarget,
    fields: EditFields,
    retry: Retry,
) -> Result<(), Failure> {
    let (group, key) = match &target {
        EditTarget::Milestone(key) => (EntityGroup::Milestone, key.to_string()),
        EditTarget::Track(key) => (EntityGroup::Track, key.to_string()),
    };
    let repo = repository(invocation)?;
    let mut hub = Hub::connect(invocation)?;
    let expected_revision = hub.revision(&repo, group, &key)?;
    let request = EditRequest {
        cwd: repo.main_root,
        entity: target,
        set: fields,
        expected_revision,
        idempotency_key: idempotency_key(invocation, retry.idempotency_key),
    };
    hub.finish("domain.edit", &request, receipt_text)
}

/// Returns the URN of `key` in the repository `project`.
///
/// # Errors
///
/// Returns a defect when the URN grammar refuses the parts, which parsed
/// keys and a loaded code never are.
pub fn urn(project: ProjectCode, key: EntityKey) -> Result<Urn, Failure> {
    Urn::new(UrnTarget::Entity {
        workspace: project.clone(),
        project: project.clone(),
        repository: project,
        key,
    })
    .map_err(|error| Failure::Defect(error.to_string()))
}

/// Admits the entity `key` by the create operation `operation`, with the
/// create document `spec`.
///
/// # Errors
///
/// Returns the failures of [`repository`], [`project_code`],
/// [`Hub::connect`] and [`Hub::finish`], and a defect when `spec` does
/// not serialize.
pub fn create(
    invocation: &Invocation,
    operation: &str,
    key: EntityKey,
    actor: String,
    spec: &impl Serialize,
    retry: Retry,
) -> Result<(), Failure> {
    let repo = repository(invocation)?;
    let urn = urn(project_code(invocation, &repo)?, key)?;
    let request = CreateRequest {
        cwd: repo.main_root,
        urn,
        expected_revision: 0,
        idempotency_key: idempotency_key(invocation, retry.idempotency_key),
        actor,
        spec: serde_json::to_value(spec).map_err(|error| Failure::Defect(error.to_string()))?,
    };
    Hub::connect(invocation)?.finish(operation, &request, receipt_text)
}

/// Returns the name of the selected instance, not yet checked as one,
/// first match wins: `flag` (the value of `--instance`), `EAWF_INSTANCE`,
/// the program name `eawf-<name>`, the `instance` of
/// `<EAWF_HOME>/instance.json` (else `test`) when `EAWF_HOME` is set, and
/// the instance compiled in.
pub(crate) fn instance_name(flag: Option<&str>) -> String {
    let program = std::env::args_os().next().and_then(|program| {
        Path::new(&program)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    });
    eawf_layout::select(flag, program.as_deref(), "eawf-", &Env::from_process())
        .name(recorded_instance)
}

/// The instance the install record in the hub home `home` names; `None`
/// when it names none or cannot be read.
fn recorded_instance(home: &Path) -> Option<String> {
    fs::read(home.join(INSTANCE_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .and_then(|record| record.get("instance")?.as_str().map(str::to_owned))
}

/// Returns the selected instance's name and roots: the endpoint, the
/// hub home, `hub.json` and the user configuration folder. Nothing is
/// connected.
///
/// # Errors
///
/// Returns a usage error for an instance name that does not parse, and a
/// defect when the home folder is unknown.
pub fn instance(invocation: &Invocation) -> Result<(String, UserRoots), Failure> {
    let user = User::host().map_err(|error| Failure::Defect(error.to_string()))?;
    let name = instance_name(invocation.instance.as_deref());
    let instance = Instance::parse(&name).map_err(|error| {
        Failure::Usage(UsageError {
            message: format!("{name:?} is not an instance name: {error}"),
            entity_ref: Some(name.clone()),
            remediation: "name an installed instance with --instance or EAWF_INSTANCE".to_owned(),
        })
    })?;
    let roots = user.roots(&instance);
    Ok((name, roots))
}

/// Connects to the hub of the selected instance and returns the
/// connection, or the connect failure unprinted; on Linux and macOS
/// nothing is started.
///
/// # Errors
///
/// Returns the failures of [`instance`].
pub fn try_connect(invocation: &Invocation) -> Result<Result<Hub<'_>, ClientError>, Failure> {
    let (_, roots) = instance(invocation)?;
    Ok(Client::connect(&roots.endpoint).map(|client| {
        let older_build = older_build(&client);
        if let Some(path) = &older_build {
            // A hint only: the verb's answer and exit stay its own.
            let _ = writeln!(
                io::stderr(),
                "eawf: the hub runs an older build of {}; {OLDER_BUILD_FIX}",
                path.display()
            );
        }
        Hub {
            client,
            invocation,
            older_build,
        }
    }))
}

/// The fix of a hub that runs an older build than the file installed.
pub const OLDER_BUILD_FIX: &str = "run eawf hub restart";

/// Returns the path of the hub's executable when the file there is no
/// longer the one the hub started from, as the connect ping named it:
/// another length or modification time, or no file. Returns `None` when
/// it is the same file or the hub named none.
fn older_build(client: &Client) -> Option<PathBuf> {
    let started = client.hub_executable()?;
    let on_disk = fs::metadata(&started.path)
        .ok()
        .and_then(|metadata| HubExecutable::from_metadata(started.path.clone(), &metadata));
    (on_disk.as_ref() != Some(started)).then(|| started.path.clone())
}

/// One connection to the hub, held for the verb's calls.
pub struct Hub<'a> {
    client: Client,
    invocation: &'a Invocation,
    older_build: Option<PathBuf>,
}

impl<'a> Hub<'a> {
    /// Returns the path of the hub's executable when the hub runs an older
    /// build than the file now there.
    #[must_use]
    pub fn older_build(&self) -> Option<&Path> {
        self.older_build.as_deref()
    }

    /// Connects to the hub of the selected instance; on Linux and macOS
    /// nothing is started.
    ///
    /// # Errors
    ///
    /// Prints the failure and returns [`Failure::Exit`] with exit 4 when
    /// the hub is not supervised, does not answer or speaks another
    /// protocol major; returns a usage error for an instance name that
    /// does not parse.
    pub fn connect(invocation: &'a Invocation) -> Result<Self, Failure> {
        try_connect(invocation)?.map_err(|error| failed(invocation, error))
    }

    /// Sends `operation` with `params` and returns its answer, printing
    /// nothing, for a verb that reads before it writes.
    ///
    /// # Errors
    ///
    /// Prints the failure and returns [`Failure::Exit`] with the status of
    /// the exit table when the hub refuses or the call fails.
    pub fn ask<P: Serialize>(&mut self, operation: &str, params: &P) -> Result<Answer, Failure> {
        match self.client.call(operation, params) {
            Ok(answered) => Ok(answered.answer),
            Err(error) => Err(failed(self.invocation, error)),
        }
    }

    /// Returns the revision of the record `key` of `group` in the
    /// repository `repo`.
    ///
    /// # Errors
    ///
    /// Prints the refusal and returns [`Failure::Exit`] when no record of
    /// `group` holds `key`, and returns a defect for an answer of another
    /// type.
    pub fn revision(&mut self, repo: &Repo, group: EntityGroup, key: &str) -> Result<u64, Failure> {
        let params = EntityShowParams {
            cwd: repo.main_root.clone(),
            group,
            key: key.to_owned(),
        };
        let answer = self.ask("entity.show", &params)?;
        if let Answer::EntityShow(shown) = answer {
            Ok(shown.record.revision)
        } else {
            Err(Failure::Defect(format!(
                "entity.show answered another type: {}",
                compact(&answer)
            )))
        }
    }

    /// Sends `operation` with `params` and prints its outcome: `text`
    /// renders a successful answer in text mode, and JSON mode prints the
    /// answer as the envelope's result.
    ///
    /// # Errors
    ///
    /// Returns [`Failure::Exit`] with the status of the exit table once a
    /// failure is printed, and a defect when stdout or stderr cannot be
    /// written.
    pub fn finish<P: Serialize>(
        mut self,
        operation: &str,
        params: &P,
        text: impl FnOnce(&Answer, &mut dyn Write) -> io::Result<()>,
    ) -> Result<(), Failure> {
        let outcome = self.client.call(operation, params);
        let exit = output::emit(
            &self.invocation.verb,
            mode(self.invocation),
            outcome,
            text,
            &mut io::stdout().lock(),
            &mut io::stderr().lock(),
        )
        .map_err(|error| Failure::Defect(error.to_string()))?;
        if exit == ExitCode::Ok {
            Ok(())
        } else {
            Err(Failure::Exit(exit))
        }
    }
}

/// Prints the failure of a call and returns the failure that exits with
/// its status.
fn failed(invocation: &Invocation, error: ClientError) -> Failure {
    let printed = output::emit(
        &invocation.verb,
        mode(invocation),
        Err(error),
        |_, _| Ok(()),
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    );
    match printed {
        Ok(exit) => Failure::Exit(exit),
        Err(error) => Failure::Defect(error.to_string()),
    }
}

/// Prints one record of `group`, read by `entity.show`.
///
/// # Errors
///
/// Returns the failures of [`repository`], [`Hub::connect`] and
/// [`Hub::finish`].
pub fn show(invocation: &Invocation, group: EntityGroup, key: String) -> Result<(), Failure> {
    let repo = repository(invocation)?;
    let params = EntityShowParams {
        cwd: repo.main_root,
        group,
        key,
    };
    Hub::connect(invocation)?.finish("entity.show", &params, record_text)
}

/// Prints every record of `group`, read by `entity.list`.
///
/// # Errors
///
/// Returns the failures of [`repository`], [`Hub::connect`] and
/// [`Hub::finish`].
pub fn list(invocation: &Invocation, group: EntityGroup) -> Result<(), Failure> {
    let repo = repository(invocation)?;
    let params = EntityListParams {
        cwd: repo.main_root,
        group,
    };
    Hub::connect(invocation)?.finish("entity.list", &params, rows_text)
}

/// Prints the projection route `route`, narrowed to `key` when one is
/// given. Text mode prints only the rows of `collection` for a list, and
/// every row with its collection for a key.
///
/// # Errors
///
/// Returns the failures of [`repository`], [`Hub::connect`] and
/// [`Hub::finish`].
pub fn route(
    invocation: &Invocation,
    route: &str,
    key: Option<String>,
    collection: &str,
) -> Result<(), Failure> {
    let repo = repository(invocation)?;
    let only = key.is_none().then_some(collection);
    let params = RouteReadParams {
        route: route.to_owned(),
        cwd: repo.main_root,
        repo: None,
        key,
        filter: None,
        limit: None,
        window: None,
    };
    Hub::connect(invocation)?.finish("projection.read", &params, |answer, out| {
        projection_text(answer, only, out)
    })
}

/// Returns `value` as one line of JSON.
fn compact(value: &impl Serialize) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

/// Returns a stored value as text: a string as it is, a list joined by
/// commas, anything else as JSON; `None` for null and an empty list.
fn field_text(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Array(items) if items.is_empty() => None,
        Value::Array(items) => Some(
            items
                .iter()
                .map(|item| field_text(item).unwrap_or_else(|| compact(item)))
                .collect::<Vec<_>>()
                .join(", "),
        ),
        Value::Bool(_) | Value::Number(_) | Value::Object(_) => Some(compact(value)),
    }
}

/// Writes one line per record: key, status and title.
fn row_line(
    out: &mut dyn Write,
    key: &str,
    status: Option<&str>,
    title: Option<&str>,
) -> io::Result<()> {
    writeln!(
        out,
        "{key}  {}  {}",
        status.unwrap_or("-"),
        title.unwrap_or_default()
    )
}

/// Renders an `entity.show` answer: the common fields, then the fields of
/// the record's group.
pub fn record_text(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let Answer::EntityShow(shown) = answer else {
        return writeln!(out, "{}", compact(answer));
    };
    let record = &shown.record;
    row_line(
        out,
        &record.key,
        record.status.as_deref(),
        record.title.as_deref(),
    )?;
    writeln!(out, "revision: {}", record.revision)?;
    if let Some(parent) = &record.parent {
        writeln!(out, "parent: {parent}")?;
    }
    if let Some(urn) = &record.urn {
        writeln!(out, "urn: {urn}")?;
    }
    let detail = serde_json::to_value(&record.detail).map_err(io::Error::other)?;
    let fields = detail
        .as_object()
        .and_then(|tagged| tagged.values().next())
        .and_then(Value::as_object);
    for (name, value) in fields.into_iter().flatten() {
        if let Some(text) = field_text(value) {
            writeln!(out, "{name}: {text}")?;
        }
    }
    Ok(())
}

/// Renders an `entity.list` answer: one line per record.
pub fn rows_text(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let Answer::EntityList(listed) = answer else {
        return writeln!(out, "{}", compact(answer));
    };
    if listed.rows.is_empty() {
        return writeln!(out, "no {} records", listed.group.as_str());
    }
    for row in &listed.rows {
        row_line(out, &row.key, row.status.as_deref(), row.title.as_deref())?;
    }
    Ok(())
}

/// Renders a `projection.read` answer: the rows of `only`, or every row
/// with its collection. The error output of a Run follows its row without
/// control characters, as a worker chose its text.
fn projection_text(answer: &Answer, only: Option<&str>, out: &mut dyn Write) -> io::Result<()> {
    let Answer::Projection(projection) = answer else {
        return writeln!(out, "{}", compact(answer));
    };
    let rows = projection
        .rows
        .iter()
        .filter(|row| only.is_none_or(|collection| row.collection == collection));
    for row in rows {
        let status = row.status.value.as_deref().or(Some("unknown"));
        if only.is_none() {
            write!(out, "{}  ", row.collection)?;
        }
        row_line(out, &row.key, status, row.title.as_deref())?;
        if let Some(text) = row.facts.get(ERROR_OUTPUT_FACT) {
            writeln!(out, "error output:")?;
            for line in text.lines() {
                let line: String = line.chars().filter(|c| !c.is_control()).collect();
                writeln!(out, "  {line}")?;
            }
        }
    }
    Ok(())
}

/// Renders the answer of a domain mutation: what it wrote, or that a dry
/// run wrote nothing, then its notes.
pub fn receipt_text(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let Answer::Domain(envelope) = answer else {
        return writeln!(out, "{}", compact(answer));
    };
    let result = envelope
        .result
        .clone()
        .and_then(|result| serde_json::from_value::<MutationResult>(result).ok());
    match result {
        Some(MutationResult { dry_run: true, .. }) => {
            writeln!(out, "{}: dry run, nothing written", envelope.operation)?;
        }
        Some(MutationResult {
            receipt: Some(receipt),
            replayed,
            ..
        }) => {
            let revision = receipt
                .revision_after
                .map(|after| format!(" at revision {after}"))
                .unwrap_or_default();
            let replayed = if replayed { " (replayed)" } else { "" };
            writeln!(
                out,
                "{}: {}{revision}{replayed}",
                envelope.operation, receipt.entity_ref
            )?;
        }
        Some(MutationResult { receipt: None, .. }) | None => {
            writeln!(out, "{}: done", envelope.operation)?;
        }
    }
    for warning in &envelope.warnings {
        writeln!(out, "note: {warning}")?;
    }
    Ok(())
}

/// Renders a `question.read` answer: an opened set with its questions, one
/// question's stored row, or the questions of a list, those the hub opened
/// first.
pub fn question_text(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let Answer::Question(view) = answer else {
        return writeln!(out, "{}", compact(answer));
    };
    match view {
        QuestionView::Set(opened) => {
            let text = render_json(&opened.set).map_err(io::Error::other)?;
            writeln!(out, "{text}")?;
            opened_text(opened, out)?;
            writeln!(out, "done: {}", opened.done)
        }
        QuestionView::One(question) => {
            let text = render_json(&question.legacy).map_err(io::Error::other)?;
            writeln!(out, "{text}")?;
            writeln!(out, "done: {}", question.done)
        }
        QuestionView::List(questions)
            if questions.sets.is_empty() && questions.legacy.is_empty() =>
        {
            writeln!(out, "no questions")
        }
        QuestionView::List(questions) => {
            for opened in &questions.sets {
                opened_text(opened, out)?;
            }
            for row in &questions.legacy {
                let named = |names: [&str; 2]| {
                    names
                        .iter()
                        .find_map(|name| row.get(*name).and_then(Value::as_str))
                };
                match (named(["id", "key"]), named(["question", "title"])) {
                    (Some(key), title) => writeln!(out, "{key}  {}", title.unwrap_or_default())?,
                    (None, _) => writeln!(out, "{}", compact(row))?,
                }
            }
            Ok(())
        }
    }
}

/// Renders the questions of the set `opened`, one line each, and the
/// commands that answer a login question which still waits.
fn opened_text(opened: &OpenedSet, out: &mut dyn Write) -> io::Result<()> {
    for question in &opened.questions {
        writeln!(out, "{}  {}", question.key, question.question)?;
        if question.gate == Gate::Login && question.status == QuestionStatus::Waiting {
            writeln!(out, "  answer in your own terminal with one of:")?;
            reply_commands(question, out)?;
        }
    }
    Ok(())
}

/// Renders the commands that answer `question`, one line for each option:
/// each can be pasted into a shell as it stands.
pub fn reply_commands(question: &Question, out: &mut dyn Write) -> io::Result<()> {
    for option in &question.options {
        writeln!(
            out,
            "    eawf question reply {} --pick {}",
            question.key, option.id
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use eawf_layout::{Class, Repo};
    use eawf_model::entity_read::EntityGroup;
    use eawf_model::error::{ErrorCode, ExitCode};
    use eawf_model::keys::MilestoneKey;
    use eawf_model::status::Status;
    use serde_json::json;

    use std::ffi::OsString;
    use std::path::Path;

    use eawf_model::error::RefusalEnvelope;

    use super::{
        config_layers, field_text, home_of, idempotency_key, key, project_code, recorded_instance,
        refusal, refuse, status, write_refusal,
    };
    use crate::usage::Failure;
    use crate::verbs::Invocation;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn invocation() -> Invocation {
        Invocation {
            verb: "task edit".to_owned(),
            json: true,
            instance: None,
            workspace: None,
            no_input: false,
        }
    }

    fn exit(failure: Failure) -> Option<ExitCode> {
        match failure {
            Failure::Exit(code) => Some(code),
            Failure::Usage(_) | Failure::Defect(_) => None,
        }
    }

    /// A managed tree in a temporary folder with `config` as its
    /// repository file, when given.
    fn tree(config: Option<&str>) -> Result<(tempfile::TempDir, Repo), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };
        fs::create_dir_all(dir.path().join(Repo::SEAL_DIR_REL))?;
        if let Some(config) = config {
            fs::write(repo.config(), config)?;
        }
        Ok((dir, repo))
    }

    fn usage_ref(failure: Failure) -> Option<String> {
        match failure {
            Failure::Usage(error) => error.entity_ref,
            Failure::Defect(_) | Failure::Exit(_) => None,
        }
    }

    #[test]
    fn status_reads_every_wire_name_and_refuses_another_word() {
        for each in Status::ALL {
            assert_eq!(status(each.as_str()).ok(), Some(*each));
        }
        for word in ["", "completed", "COMPLETED ", "DONE"] {
            let refused = status(word).err().and_then(usage_ref);
            assert_eq!(refused.as_deref(), Some(word), "{word:?}");
        }
    }

    #[test]
    fn key_parses_its_group_and_refuses_another_shape() {
        let parsed: Option<MilestoneKey> = key("MLS-0012", EntityGroup::Milestone).ok();
        assert_eq!(
            parsed.map(|key| key.to_string()).as_deref(),
            Some("MLS-0012")
        );
        for word in ["", "MLS-12", "MLS-00120", "BAT-0012"] {
            let refused = key::<MilestoneKey>(word, EntityGroup::Milestone)
                .err()
                .and_then(usage_ref);
            assert_eq!(refused.as_deref(), Some(word), "{word:?}");
        }
    }

    #[test]
    fn idempotency_key_keeps_a_given_key_and_names_the_verb_otherwise() {
        let invocation = invocation();
        assert_eq!(idempotency_key(&invocation, Some("k-1".to_owned())), "k-1");
        assert_eq!(idempotency_key(&invocation, Some(String::new())), "");
        let first = idempotency_key(&invocation, None);
        let second = idempotency_key(&invocation, None);
        assert!(first.starts_with("task-edit-"), "{first}");
        assert_eq!(first.len(), "task-edit-".len() + 16);
        assert_ne!(first, second);
    }

    #[test]
    fn config_layers_refuses_a_key_its_layer_may_not_set_with_exit_2() -> TestResult {
        let (_dir, repo) = tree(Some(
            "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n\n[accounts.claude]\nauth = \"oauth\"\n",
        ))?;
        let refused = config_layers(&invocation(), &repo).err().and_then(exit);
        assert_eq!(refused, Some(ExitCode::ValidationError));
        Ok(())
    }

    #[test]
    fn config_layers_and_project_code_read_a_valid_tree_and_an_absent_file() -> TestResult {
        let (_dir, repo) = tree(Some(
            "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
        ))?;
        let code = project_code(&invocation(), &repo).map_err(|_| "a valid tree")?;
        assert_eq!(code.as_str(), "ABC");
        let (_dir, bare) = tree(None)?;
        let loaded = config_layers(&invocation(), &bare).map_err(|_| "an absent file")?;
        assert!(loaded.repository.is_none() && loaded.local.is_none());
        let missing = project_code(&invocation(), &bare).err().and_then(exit);
        assert_eq!(missing, Some(ExitCode::ValidationError));
        Ok(())
    }

    #[test]
    fn refuse_exits_with_the_status_of_its_first_code() {
        let errors = vec![
            refusal(ErrorCode::RepoNotRegistered, "a".to_owned(), None, ""),
            refusal(ErrorCode::SchemaValidationFailed, "b".to_owned(), None, ""),
        ];
        assert_eq!(
            exit(refuse(&invocation(), errors)),
            Some(ExitCode::UserError)
        );
        assert_eq!(
            exit(refuse(&invocation(), Vec::new())),
            Some(ExitCode::InternalError)
        );
    }

    #[test]
    fn recorded_instance_reads_the_install_record_else_none() -> TestResult {
        let dir = tempfile::tempdir()?;
        assert_eq!(recorded_instance(dir.path()), None);
        fs::write(dir.path().join("instance.json"), "{")?;
        assert_eq!(recorded_instance(dir.path()), None);
        fs::write(dir.path().join("instance.json"), r#"{"instance": "dev"}"#)?;
        assert_eq!(recorded_instance(dir.path()).as_deref(), Some("dev"));
        Ok(())
    }

    #[test]
    fn field_text_skips_null_and_empty_lists_and_joins_lists() {
        assert_eq!(field_text(&json!(null)), None);
        assert_eq!(field_text(&json!([])), None);
        assert_eq!(field_text(&json!("x")).as_deref(), Some("x"));
        assert_eq!(field_text(&json!(["a", 1])).as_deref(), Some("a, 1"));
        assert_eq!(field_text(&json!(true)).as_deref(), Some("true"));
        assert_eq!(field_text(&json!({"a": 1})).as_deref(), Some("{\"a\":1}"));
    }

    #[test]
    fn home_of_takes_eawf_root_then_w_then_the_cwd() {
        let cwd = Path::new("/w/sub");
        let root = || Some(OsString::from("/r"));
        assert_eq!(home_of(cwd, root(), Some("/x")), Path::new("/r"));
        assert_eq!(home_of(cwd, None, Some("/x")), Path::new("/x"));
        assert_eq!(home_of(cwd, None, Some("x")), Path::new("/w/sub/x"));
        assert_eq!(
            home_of(cwd, Some(OsString::from("r")), None),
            Path::new("/w/sub/r")
        );
        assert_eq!(home_of(cwd, None, None), cwd);
    }

    #[test]
    fn write_refusal_prints_the_message_with_no_error_and_the_exit_line() -> TestResult {
        let envelope = RefusalEnvelope {
            operation: "hub stop".to_owned(),
            exit: ExitCode::DaemonUnreachable,
            errors: Vec::new(),
            message: Some("hub not running".to_owned()),
            correlation_id: None,
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        write_refusal(false, &envelope, &mut out, &mut err)?;
        assert!(out.is_empty());
        assert_eq!(
            String::from_utf8(err)?,
            "error: hub not running\nexit_code: 4 (DAEMON_UNREACHABLE)\n"
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        write_refusal(true, &envelope, &mut out, &mut err)?;
        assert!(err.is_empty());
        let document: serde_json::Value = serde_json::from_slice(&out)?;
        assert_eq!(document["status"], "refused");
        assert_eq!(document["exit_code"], 4);
        assert_eq!(document["errors"], json!([]));
        assert_eq!(document["message"], "hub not running");
        let with_error = RefusalEnvelope {
            errors: vec![refusal(
                ErrorCode::UsageError,
                "bad".to_owned(),
                None,
                "fix it",
            )],
            message: None,
            ..envelope
        };
        let (mut out, mut err) = (Vec::new(), Vec::new());
        write_refusal(false, &with_error, &mut out, &mut err)?;
        assert_eq!(
            String::from_utf8(err)?,
            "error: bad\nhint: fix it\nexit_code: 4 (DAEMON_UNREACHABLE)\n"
        );
        let (mut out, mut err) = (Vec::new(), Vec::new());
        write_refusal(true, &with_error, &mut out, &mut err)?;
        let document: serde_json::Value = serde_json::from_slice(&out)?;
        assert_eq!(document["message"], serde_json::Value::Null);
        Ok(())
    }
}
