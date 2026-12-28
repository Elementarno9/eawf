//! `eawf config`: read, change and check the layered configuration.
//!
//! `list`, `get`, `explain`, `check` and `schema` read the layer files
//! themselves through the configuration library and need no hub. `set`,
//! `unset` and `edit` change a file only through the hub's
//! `config.propose`, which validates the change, applies it, holds a
//! guarded loosening for the operator or refuses it.

use std::collections::BTreeMap;
use std::fmt::Display;
use std::fs;
use std::io;
use std::path::Path;

use clap::{Args, Subcommand, ValueEnum};
use eawf_cli::decode::Answer;
use eawf_config::catalogue::CATALOGUE;
use eawf_config::edit;
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_config::verbs::{self, FileScope, LayerName, Outcome};
use eawf_layout::{DiscoverError, Repo};
use eawf_model::error::{ErrorCode, ExitCode, render_json};
use eawf_model::hub_control::{ConfigProposal, ProposalLayer, ProposalOp, ProposeOutcome};
use eawf_model::keys::ProjectCode;
use serde::Serialize;

use super::{DEV6, Invocation, setup, word_not_built};
use crate::cli::{print_envelope, print_text};
use crate::hub_call::{self, Hub, Retry};
use crate::usage::{Failure, UsageError};

/// The verbs of `eawf config`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// List the effective configuration with the layer of each value.
    List,
    /// Print one configuration value.
    Get(Get),
    /// Propose a configuration value.
    Set(Set),
    /// Propose removing a configuration value.
    Unset(Unset),
    /// Open a configuration layer in the editor.
    Edit(Edit),
    /// Explain a configuration leaf and where its value comes from.
    Explain(Explain),
    /// Check the configuration layers.
    Check(Check),
    /// Print the configuration schema.
    Schema(Schema),
}

/// Arguments of `eawf config get`.
#[derive(Debug, Args)]
pub struct Get {
    /// The configuration leaf, such as statusline.limit_scale.
    #[arg(value_name = "LEAF")]
    pub leaf: String,
}

/// The layer flags of the verbs that write one file.
#[derive(Debug, Args)]
pub struct LayerFlags {
    /// Write the user file.
    #[arg(long, conflicts_with = "local")]
    pub user: bool,
    /// Write the repository's local file.
    #[arg(long)]
    pub local: bool,
}

impl LayerFlags {
    const fn layer(&self) -> Option<ProposalLayer> {
        match (self.user, self.local) {
            (true, _) => Some(ProposalLayer::User),
            (false, true) => Some(ProposalLayer::Local),
            (false, false) => None,
        }
    }
}

/// Arguments of `eawf config set`.
#[derive(Debug, Args)]
pub struct Set {
    /// The configuration leaf.
    #[arg(value_name = "LEAF")]
    pub leaf: String,

    /// The value to set: a TOML literal such as 3, '"ask"' or '["a"]', or
    /// a plain word such as ask for a leaf that holds a string.
    #[arg(value_name = "VALUE")]
    pub value: Option<String>,

    /// Add one item, a TOML literal, to the leaf's list.
    #[arg(long, value_name = "ITEM", conflicts_with_all = ["value", "remove"])]
    pub add: Option<String>,

    /// Remove one item, a TOML literal, from the leaf's list.
    #[arg(long, value_name = "ITEM", conflicts_with = "value")]
    pub remove: Option<String>,

    /// The file to write; without one the leaf's natural layer.
    #[command(flatten)]
    pub layer: LayerFlags,

    /// Write the user file's projects.<CODE> table.
    #[arg(long, value_name = "CODE")]
    pub project: Option<String>,

    /// The idempotency key of the proposal.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf config unset`.
#[derive(Debug, Args)]
pub struct Unset {
    /// The configuration leaf.
    #[arg(value_name = "LEAF")]
    pub leaf: String,

    /// The file to remove the leaf from; without one the leaf's natural
    /// layer.
    #[command(flatten)]
    pub layer: LayerFlags,

    /// The idempotency key of the proposal.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf config edit`.
#[derive(Debug, Args)]
pub struct Edit {
    /// The file to edit; without one the repository file.
    #[command(flatten)]
    pub layer: LayerFlags,
}

/// Arguments of `eawf config explain`.
#[derive(Debug, Args)]
pub struct Explain {
    /// The configuration leaf.
    #[arg(value_name = "LEAF")]
    pub leaf: String,
}

/// Arguments of `eawf config check`.
#[derive(Debug, Args)]
pub struct Check {
    /// Rewrite the local layers to fix what the check finds.
    #[arg(long)]
    pub fix: bool,

    /// Check the layers composed into one configuration.
    #[arg(long)]
    pub composed: bool,
}

/// Arguments of `eawf config schema`.
#[derive(Debug, Args)]
pub struct Schema {
    /// The file whose schema to print.
    #[arg(long, value_enum, default_value_t = Scope::Repo)]
    pub scope: Scope,
}

/// The configuration file `config schema` describes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Scope {
    /// The user file.
    User,
    /// The repository file.
    Repo,
    /// The local file.
    Local,
}

/// The first line of a user or local file that does not exist yet, as the
/// hub writes it.
const NEW_FILE: &str = "schema_version = \"2.0\"\n";

/// The prefix of the lines `config edit` adds above a file that failed
/// its validation; they are dropped before the next validation.
const FINDING_PREFIX: &str = "# eawf: ";

/// Runs `eawf config` and its verbs.
///
/// # Errors
///
/// Returns a usage error for a command line or a tree the verb cannot use,
/// the refusal of [`operators_login`] for a change of a provider login, and
/// [`Failure::Exit`] with the status of an outcome already printed.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Schema(Schema { scope }) => {
            let scope = match scope {
                Scope::User => FileScope::User,
                Scope::Repo => FileScope::Repo,
                Scope::Local => FileScope::Local,
            };
            print_text(&eawf_model::schema::render(&verbs::schema(scope)));
            Ok(())
        }
        Command::List => read(invocation, |inputs, env| {
            verbs::list(&CATALOGUE, inputs, env, None)
        }),
        Command::Get(Get { leaf }) => read(invocation, |inputs, env| {
            verbs::get(&CATALOGUE, inputs, env, &leaf)
        }),
        Command::Explain(Explain { leaf }) => read(invocation, |inputs, env| {
            verbs::explain(&CATALOGUE, inputs, env, &leaf)
        }),
        // This release's catalogue renames and retires no key, so `--fix`
        // finds nothing to rewrite.
        Command::Check(Check { composed: true, .. }) => {
            Err(word_not_built(invocation, "--composed", DEV6).into())
        }
        Command::Check(Check {
            fix: _,
            composed: false,
        }) => read(invocation, |inputs, _| verbs::check(&CATALOGUE, inputs)),
        Command::Set(set) => {
            operators_login(invocation, &set.leaf)?;
            // clap lets at most one of the three through.
            let (op, value) = match (set.value, set.add, set.remove) {
                (_, Some(item), _) => (ProposalOp::Add, item),
                (_, None, Some(item)) => (ProposalOp::Remove, item),
                (Some(value), None, None) => (
                    ProposalOp::Set,
                    edit::set_literal(&CATALOGUE, &set.leaf, &value),
                ),
                (None, None, None) => return Err(missing_value()),
            };
            let project = set.project.as_deref().map(project_code).transpose()?;
            let change = Change {
                key: set.leaf,
                op,
                value: Some(value),
                layer: set.layer.layer(),
                project,
                idempotency_key: set.retry.idempotency_key,
            };
            propose(invocation, &[change])
        }
        Command::Unset(unset) => {
            operators_login(invocation, &unset.leaf)?;
            let change = Change {
                key: unset.leaf,
                op: ProposalOp::Unset,
                value: None,
                layer: unset.layer.layer(),
                project: None,
                idempotency_key: unset.retry.idempotency_key,
            };
            propose(invocation, &[change])
        }
        Command::Edit(edit) => self::edit(invocation, edit.layer.layer()),
    }
}

/// Keeps an agent session from changing `key` when it says which login the
/// workers of a provider use: who pays is the operator's choice, as in the
/// answer to the login question. Any other key passes.
///
/// # Errors
///
/// Returns the refusal of [`setup::operator_only`], exit 2.
fn operators_login(invocation: &Invocation, key: &str) -> Result<(), Failure> {
    if !key.starts_with("accounts.") {
        return Ok(());
    }
    setup::operator_only(
        invocation,
        &format!("change {key}"),
        key,
        &format!("change {key} in your own terminal"),
    )
}

fn missing_value() -> Failure {
    Failure::Usage(UsageError {
        message: "eawf config set needs a value, --add or --remove".to_owned(),
        entity_ref: None,
        remediation: "run eawf help config set".to_owned(),
    })
}

fn project_code(text: &str) -> Result<ProjectCode, Failure> {
    text.parse().map_err(|error: eawf_model::keys::KeyError| {
        Failure::Usage(UsageError {
            message: format!("{text:?} is not a project code: {error}"),
            entity_ref: Some(text.to_owned()),
            remediation: "pass the code of a registered repository, such as ABC".to_owned(),
        })
    })
}

/// The layer files of the configuration a command sees, each with its
/// label; a file that does not exist is `None`.
#[derive(Debug)]
struct Files {
    user: (String, Option<String>),
    /// The repository and local files; `None` outside a repository.
    repo: Option<RepoFiles>,
}

#[derive(Debug)]
struct RepoFiles {
    repository: Option<String>,
    local: Option<String>,
}

impl Files {
    /// Reads the user file of the selected instance and, inside a
    /// repository, its repository and local files.
    fn read(invocation: &Invocation) -> Result<Self, Failure> {
        let (_, roots) = hub_call::instance(invocation)?;
        let user_path = roots.config.join("config.toml");
        let user = read_file(&user_path)?;
        let repo = match repository(invocation)? {
            None => None,
            Some(repo) => Some(RepoFiles {
                repository: read_file(&repo.config())?,
                local: read_file(&repo.main_root.join(Repo::LOCAL_CONFIG_REL))?,
            }),
        };
        Ok(Self {
            user: (user_label(&user_path), user),
            repo,
        })
    }

    fn inputs(&self) -> LayerInputs<'_> {
        fn layer<'a>(file: &'static str, text: Option<&'a String>) -> Option<LayerText<'a>> {
            text.map(|text| LayerText { file, text })
        }
        LayerInputs {
            user: self.user.1.as_deref().map(|text| LayerText {
                file: &self.user.0,
                text,
            }),
            repository: self
                .repo
                .as_ref()
                .and_then(|repo| layer(Repo::CONFIG_REL, repo.repository.as_ref())),
            local: self
                .repo
                .as_ref()
                .and_then(|repo| layer(Repo::LOCAL_CONFIG_REL, repo.local.as_ref())),
        }
    }
}

/// Reads `path`; `None` when it does not exist.
fn read_file(path: &Path) -> Result<Option<String>, Failure> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(Failure::Usage(UsageError {
            message: format!("cannot read {}: {error}", path.display()),
            entity_ref: None,
            remediation: format!("check the permissions of {}", path.display()),
        })),
    }
}

/// Labels the user file under `~` when it lies below the home folder.
fn user_label(path: &Path) -> String {
    std::env::home_dir()
        .and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf))
        .map_or_else(
            || path.display().to_string(),
            |below| format!("~/{}", below.display()),
        )
}

/// The managed repository the command runs in; `None` outside one, where
/// only the user file applies. The layer files are not loaded here: each
/// verb reports their findings itself.
fn repository(invocation: &Invocation) -> Result<Option<Repo>, Failure> {
    match hub_call::discover(invocation) {
        Ok(repo) => Ok(Some(repo)),
        Err(DiscoverError::NotManaged { .. }) => Ok(None),
        Err(error) => Err(hub_call::refuse(
            invocation,
            vec![hub_call::refusal(
                ErrorCode::RepoNotRegistered,
                error.to_string(),
                None,
                "",
            )],
        )),
    }
}

/// The process environment, the named override variables among it; a
/// variable that is not UTF-8 overrides nothing.
fn environment() -> BTreeMap<String, String> {
    std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect()
}

/// Runs a reading verb over the layer files the command sees and prints
/// its outcome: the document with `--json`, else the result's text on
/// stdout or the refusal on stderr.
fn read<T: Serialize + Display>(
    invocation: &Invocation,
    verb: impl FnOnce(&LayerInputs<'_>, &BTreeMap<String, String>) -> Outcome<T>,
) -> Result<(), Failure> {
    let files = Files::read(invocation)?;
    let outcome = verb(&files.inputs(), &environment());
    match outcome.document {
        Ok(envelope) if invocation.json => {
            let text =
                render_json(&envelope).map_err(|error| Failure::Defect(error.to_string()))?;
            print_text(&format!("{text}\n"));
        }
        Ok(envelope) => print_text(&envelope.result.to_string()),
        Err(refusal) => return Err(hub_call::refuse(invocation, refusal.errors)),
    }
    if outcome.exit == eawf_model::error::ExitCode::Ok {
        Ok(())
    } else {
        Err(Failure::Exit(outcome.exit))
    }
}

/// One change to send as a `config.propose`.
#[derive(Debug)]
struct Change {
    key: String,
    op: ProposalOp,
    value: Option<String>,
    layer: Option<ProposalLayer>,
    project: Option<ProjectCode>,
    /// The key `--idempotency-key` gives; a fresh one when absent.
    idempotency_key: Option<String>,
}

/// Sends each change as one `config.propose` over one connection and
/// prints each answer; stops at the first change that is refused or held,
/// which exits with the status of its refusal: 2 for a value outside the
/// key's type, range or layer, 6 for a guarded loosening waiting for the
/// operator. The request's `cwd` is the main checkout, or the directory
/// the command runs for outside a repository, where only the user file is
/// written.
fn propose(invocation: &Invocation, changes: &[Change]) -> Result<(), Failure> {
    let cwd = match repository(invocation)? {
        Some(repo) => repo.main_root,
        None => hub_call::repo_home(invocation)?,
    };
    let mut hub = Hub::connect(invocation)?;
    for change in changes {
        let request = ConfigProposal {
            idempotency_key: hub_call::idempotency_key(invocation, change.idempotency_key.clone()),
            cwd: cwd.clone(),
            key: change.key.clone(),
            op: change.op,
            value: change.value.clone(),
            layer: change.layer,
            project: change.project.clone(),
            dry_run: false,
        };
        let Answer::ConfigPropose(answer) = hub.ask("config.propose", &request)? else {
            return Err(Failure::Defect(
                "config.propose answered another type".to_owned(),
            ));
        };
        // A refused or held proposal is an answer, not an error frame; it
        // exits as the refusal it carries.
        if answer.outcome != ProposeOutcome::Applied {
            return Err(hub_call::refuse(invocation, answer.errors));
        }
        if invocation.json {
            print_envelope(&invocation.verb, &answer)?;
        } else {
            print_text(&format!(
                "{}{} {} in {}\n",
                answer.diff,
                change.key,
                verb_done(change.op),
                answer.file
            ));
        }
    }
    Ok(())
}

const fn verb_done(op: ProposalOp) -> &'static str {
    match op {
        ProposalOp::Set => "set",
        ProposalOp::Unset => "unset",
        ProposalOp::Add => "added to",
        ProposalOp::Remove => "removed from",
    }
}

/// The file `config edit` opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditTarget {
    User,
    Repository,
    Local,
}

/// `config edit`: opens `$VISUAL`, else `$EDITOR`, else `vi`, on a copy of
/// one layer file and validates the saved copy. A copy that fails is
/// reopened with each finding as a comment line on top; saving it
/// unchanged abandons the edit, which exits 2. A valid copy is applied
/// key by key through `config.propose`, so the hub stays the one writer;
/// nothing of it is when an agent session changed a provider login in it.
/// Under `--no-input` it opens nothing and exits 6 (`NEEDS_OPERATOR`).
fn edit(invocation: &Invocation, layer: Option<ProposalLayer>) -> Result<(), Failure> {
    if invocation.no_input {
        return Err(hub_call::refuse_exit(
            invocation,
            ExitCode::NeedsOperator,
            "eawf config edit opens an editor and --no-input forbids it; change one key with eawf config set",
        ));
    }
    let files = Files::read(invocation)?;
    let which = match layer {
        Some(ProposalLayer::User) => EditTarget::User,
        Some(ProposalLayer::Local) => EditTarget::Local,
        None => EditTarget::Repository,
    };
    let (label, old) = match (which, &files.repo) {
        (EditTarget::User, _) => (files.user.0.clone(), files.user.1.clone()),
        (EditTarget::Repository, Some(repo)) => {
            (Repo::CONFIG_REL.to_owned(), repo.repository.clone())
        }
        (EditTarget::Local, Some(repo)) => (Repo::LOCAL_CONFIG_REL.to_owned(), repo.local.clone()),
        (EditTarget::Repository | EditTarget::Local, None) => {
            return Err(Failure::Usage(UsageError {
                message: "not inside an eawf repository".to_owned(),
                entity_ref: None,
                remediation: "cd into a repository, or pass --user".to_owned(),
            }));
        }
    };
    let old = old.unwrap_or_else(|| NEW_FILE.to_owned());
    let copy = std::env::temp_dir().join(format!(
        "{}.toml",
        hub_call::idempotency_key(invocation, None)
    ));
    let mut shown = old.clone();
    let new = loop {
        fs::write(&copy, &shown).map_err(|error| Failure::Defect(error.to_string()))?;
        open_editor(&copy)?;
        let saved =
            fs::read_to_string(&copy).map_err(|error| Failure::Defect(error.to_string()))?;
        let text: String = saved
            .lines()
            .filter(|line| !line.starts_with(FINDING_PREFIX))
            .map(|line| format!("{line}\n"))
            .collect();
        let error = match load::layers(&CATALOGUE, &single(which, &label, &text)) {
            Ok(_) => break text,
            Err(error) => error,
        };
        if saved == shown {
            let _ = fs::remove_file(&copy);
            return Err(hub_call::refuse(
                invocation,
                vec![hub_call::refusal(
                    error.code(),
                    format!("edit abandoned: {error}"),
                    None,
                    "run eawf config edit again",
                )],
            ));
        }
        shown = format!("{FINDING_PREFIX}{error}\n{text}");
    };
    let _ = fs::remove_file(&copy);
    let changes = changes(which, &label, &old, &new);
    if changes.is_empty() {
        print_text("no change\n");
        return Ok(());
    }
    for change in &changes {
        operators_login(invocation, &change.key)?;
    }
    propose(invocation, &changes)
}

/// Runs the operator's editor on `path` and waits for it.
fn open_editor(path: &Path) -> Result<(), Failure> {
    let editor = ["VISUAL", "EDITOR"]
        .iter()
        .find_map(|name| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.trim().is_empty())
        })
        .unwrap_or_else(|| "vi".to_owned());
    let mut words = editor.split_whitespace();
    let program = words.next().unwrap_or("vi");
    let status = eawf_layout::process::command(program)
        .args(words)
        .arg(path)
        .status()
        .map_err(|error| {
            Failure::Usage(UsageError {
                message: format!("cannot start the editor {program}: {error}"),
                entity_ref: None,
                remediation: "set EDITOR to an editor on PATH".to_owned(),
            })
        })?;
    if status.success() {
        Ok(())
    } else {
        Err(Failure::Usage(UsageError {
            message: format!("the editor {program} exited with {status}"),
            entity_ref: None,
            remediation: "run eawf config edit again".to_owned(),
        }))
    }
}

/// The inputs holding `text` as the one file `which` names.
fn single<'a>(which: EditTarget, label: &'a str, text: &'a str) -> LayerInputs<'a> {
    let file = Some(LayerText { file: label, text });
    match which {
        EditTarget::User => LayerInputs {
            user: file,
            ..LayerInputs::default()
        },
        EditTarget::Repository => LayerInputs {
            repository: file,
            ..LayerInputs::default()
        },
        EditTarget::Local => LayerInputs {
            local: file,
            ..LayerInputs::default()
        },
    }
}

/// The value the one file of `inputs` writes for `key`, as a TOML literal;
/// `None` when it writes none. A guarded value the ratchet holds as looser
/// than the built-in one is still the file's value.
fn file_value(inputs: &LayerInputs<'_>, key: &str) -> Option<String> {
    let explained = verbs::explain(&CATALOGUE, inputs, &BTreeMap::new(), key)
        .document
        .ok()?
        .result;
    if explained.winner.layer != LayerName::Builtin {
        return explained.value.map(|value| value.to_string());
    }
    explained
        .ratchet
        .into_iter()
        .find(|row| row.layer.layer != LayerName::Builtin)
        .map(|row| row.value.to_string())
}

/// The keys a file sets, each as written for the user file's
/// `projects.<CODE>.` tables too.
fn origins(inputs: &LayerInputs<'_>) -> Vec<String> {
    let Ok(layers) = load::layers(&CATALOGUE, inputs) else {
        return Vec::new();
    };
    let user = layers.user.map(|file| file.origins);
    let repository = layers.repository.map(|file| file.origins);
    let local = layers.local.map(|file| file.origins);
    user.or(repository)
        .or(local)
        .unwrap_or_default()
        .into_iter()
        .map(|origin| origin.key)
        .collect()
}

/// The proposals that turn the file `old` into `new`: a set for each key
/// whose value changed or is new, an unset for each key `new` drops.
fn changes(which: EditTarget, label: &str, old: &str, new: &str) -> Vec<Change> {
    let before = single(which, label, old);
    let after = single(which, label, new);
    let (old_keys, new_keys) = (origins(&before), origins(&after));
    let layer = match which {
        EditTarget::User => Some(ProposalLayer::User),
        EditTarget::Local => Some(ProposalLayer::Local),
        EditTarget::Repository => None,
    };
    let change = |key: &str, op: ProposalOp, value: Option<String>| {
        // A key of the user file's projects.<CODE> table is proposed as
        // the key with that project.
        let project = key
            .strip_prefix("projects.")
            .and_then(|rest| rest.split_once('.'))
            .and_then(|(code, rest)| Some((code.parse::<ProjectCode>().ok()?, rest)));
        match project {
            Some((code, rest)) => Change {
                key: rest.to_owned(),
                op,
                value,
                layer: None,
                project: Some(code),
                idempotency_key: None,
            },
            None => Change {
                key: key.to_owned(),
                op,
                value,
                layer,
                project: None,
                idempotency_key: None,
            },
        }
    };
    let mut proposals = Vec::new();
    for key in &new_keys {
        let value = file_value(&after, key);
        if value.is_some() && value != file_value(&before, key) {
            proposals.push(change(key, ProposalOp::Set, value));
        }
    }
    for key in old_keys.iter().filter(|key| !new_keys.contains(key)) {
        proposals.push(change(key, ProposalOp::Unset, None));
    }
    proposals
}
