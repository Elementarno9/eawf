//! The read verbs of `eawf config`: `list`, `get`, `explain`, `check` and
//! `schema`.
//!
//! Each verb but `schema` returns an [`Outcome`]: the status the process
//! exits with and the document `--json` prints, rendered by
//! [`eawf_model::error::render_json`]. The text rendering of a success is
//! the `Display` of its result; a refusal is rendered by the command line
//! like every other refusal. The verbs read the files the caller found and
//! the environment it passes, and never write.

use std::collections::BTreeMap;
use std::fmt;

use schemars::{Schema, SchemaGenerator};
use serde::{Serialize, Serializer};
use toml::Value;

use crate::catalogue::{Catalogue, DefaultValue, Group, Scope, Setting, ValueType};
use crate::load::{self, LayerInputs, LayerText, Layers, LoadError, LoadedFile};
use crate::merge::{self, Effective, Position, RatchetOutcome, Setter, Source};
use crate::model::{LocalFile, RepositoryFile, UserFile};
use eawf_model::error::{
    DomainError, ErrorCode, ExitCode, OkStatus, RefusalEnvelope, SuccessEnvelope,
};

/// What one verb produced.
#[derive(Debug, Clone, PartialEq)]
pub struct Outcome<T> {
    /// The status the process exits with.
    pub exit: ExitCode,
    /// The success envelope, or the refusal envelope of a verb that was
    /// refused; either is the whole `--json` document.
    pub document: Result<SuccessEnvelope<T>, RefusalEnvelope>,
}

fn success<T>(verb: &str, exit: ExitCode, result: T) -> Outcome<T> {
    Outcome {
        exit,
        document: Ok(SuccessEnvelope {
            status: OkStatus::Ok,
            operation: format!("config {verb}"),
            result,
        }),
    }
}

/// Every refusal of these verbs is a validation error: a layer file that
/// does not load, or a key the catalogue does not hold.
fn refused<T>(verb: &str, error: DomainError) -> Outcome<T> {
    Outcome {
        exit: ExitCode::ValidationError,
        document: Err(RefusalEnvelope {
            operation: format!("config {verb}"),
            exit: ExitCode::ValidationError,
            errors: vec![error],
            message: None,
            correlation_id: None,
        }),
    }
}

/// The layer a value comes from, and where in it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Provenance {
    /// The layer.
    pub layer: LayerName,
    /// The file label, for a value from a file.
    pub file: Option<String>,
    /// The 1-based line of the key, for a value from a file.
    pub line: Option<usize>,
    /// The variable, for a value from the environment.
    pub variable: Option<&'static str>,
}

/// The name of a layer as the verbs print it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LayerName {
    /// The catalogue's built-in value.
    Builtin,
    /// The user file.
    User,
    /// The user file's `projects.<CODE>` table for this repository.
    Project,
    /// The repository file.
    Repository,
    /// The local file.
    Local,
    /// A named environment variable.
    Env,
}

impl LayerName {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Builtin => "builtin",
            Self::User => "user",
            Self::Project => "project",
            Self::Repository => "repository",
            Self::Local => "local",
            Self::Env => "env",
        }
    }
}

impl Provenance {
    fn of(source: &Source) -> Self {
        let in_file = |layer, position: &Position| Self {
            layer,
            file: Some(position.file.clone()),
            line: Some(position.line),
            variable: None,
        };
        match source {
            Source::Builtin => Self {
                layer: LayerName::Builtin,
                file: None,
                line: None,
                variable: None,
            },
            Source::User(position) => in_file(LayerName::User, position),
            Source::Project(position) => in_file(LayerName::Project, position),
            Source::Repository(position) => in_file(LayerName::Repository, position),
            Source::Local(position) => in_file(LayerName::Local, position),
            Source::Env(variable) => Self {
                layer: LayerName::Env,
                file: None,
                line: None,
                variable: Some(variable),
            },
        }
    }

    /// `file:line`, the variable, or nothing for the built-in layer.
    fn place(&self) -> String {
        match (&self.file, self.line, self.variable) {
            (Some(file), Some(line), _) => format!("{file}:{line}"),
            (_, _, Some(variable)) => variable.to_owned(),
            _ => String::new(),
        }
    }
}

impl fmt::Display for Provenance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let place = self.place();
        if place.is_empty() {
            f.write_str(self.layer.as_str())
        } else {
            write!(f, "{} {place}", self.layer.as_str())
        }
    }
}

/// One layer's value for a key.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LayerValue {
    /// Where the value comes from.
    pub layer: Provenance,
    /// The value as the layer wrote it.
    pub value: Value,
}

impl LayerValue {
    fn of(setter: &Setter) -> Self {
        Self {
            layer: Provenance::of(&setter.source),
            value: setter.value.clone(),
        }
    }
}

/// Renders a value as its TOML literal, or `unset`.
fn literal(value: Option<&Value>) -> String {
    value.map_or_else(|| "unset".to_owned(), Value::to_string)
}

fn resolve(
    catalogue: &Catalogue<'_>,
    inputs: &LayerInputs<'_>,
    env: &BTreeMap<String, String>,
) -> Result<Effective, DomainError> {
    let layers = load::layers(catalogue, inputs).map_err(|error| DomainError {
        code: error.code(),
        message: error.to_string(),
        entity_ref: locate(&error).key.map(str::to_owned),
        guard: None,
        remediation: "run eawf config check to list every finding".to_owned(),
    })?;
    Ok(merge::resolve(catalogue, &layers, env))
}

/// Whether `key` is the key of `setting`, or one of the keys its `<p>`
/// segment stands for.
fn names(setting: &Setting, key: &str) -> bool {
    match setting.key.split_once("<p>") {
        None => setting.key == key,
        Some((prefix, suffix)) => key
            .strip_prefix(prefix)
            .and_then(|rest| rest.strip_suffix(suffix))
            .is_some_and(|provider| !provider.is_empty() && !provider.contains('.')),
    }
}

/// The refusal of a key the effective configuration does not hold, naming
/// the nearest key it does.
fn unknown_key(key: &str, effective: &Effective) -> DomainError {
    let nearest = effective
        .settings
        .keys()
        .min_by_key(|candidate| edit_distance(candidate, key));
    let (message, remediation) = nearest.map_or_else(
        || (format!("{key} is not a configuration key"), String::new()),
        |nearest| {
            (
                format!("{key} is not a configuration key; nearest valid key: {nearest}"),
                format!("did you mean {nearest}?"),
            )
        },
    );
    DomainError {
        code: ErrorCode::SchemaValidationFailed,
        message,
        entity_ref: Some(key.to_owned()),
        guard: None,
        remediation,
    }
}

/// The Levenshtein distance of two strings, in characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut current = Vec::with_capacity(b.len() + 1);
        current.push(i + 1);
        for (j, cb) in b.iter().enumerate() {
            let substitution = previous[j] + usize::from(ca != *cb);
            current.push(substitution.min(previous[j + 1] + 1).min(current[j] + 1));
        }
        previous = current;
    }
    previous[b.len()]
}

// ---------------------------------------------------------------------------
// list

/// The result of `config list`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Listing {
    /// One row per catalogue key, in catalogue order.
    pub keys: Vec<ListRow>,
}

/// One catalogue key in `config list`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ListRow {
    /// The catalogue key; a `<p>` segment stands for each provider.
    pub key: &'static str,
    /// `repo`, `user`, `personal` or `guarded`.
    pub scope: &'static str,
    /// The type and allowed values.
    #[serde(rename = "type")]
    pub value_type: String,
    /// The built-in value as a TOML literal, `unset`, or how it is derived.
    pub default: String,
    /// The function that reads the key.
    pub reader: &'static str,
    /// The effective value of the key, or of each key its `<p>` segment
    /// stands for.
    pub values: Vec<KeyValue>,
}

/// The effective value of one key and the layer it won in.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct KeyValue {
    /// The key, `<p>` spelled out.
    pub key: String,
    /// The effective value; `None` when it is unset.
    pub value: Option<Value>,
    /// The layer whose value won.
    pub layer: Provenance,
}

/// Lists every catalogue key, or those of `group`, with its effective
/// value, winning layer, scope, type, default and reader.
///
/// `inputs` holds the layer files the caller found and `env` the
/// environment the named override variables are read from.
///
/// Returns the listing with exit 0, or a refusal with exit 2 when a layer
/// file does not load.
#[must_use]
pub fn list(
    catalogue: &Catalogue<'_>,
    inputs: &LayerInputs<'_>,
    env: &BTreeMap<String, String>,
    group: Option<Group>,
) -> Outcome<Listing> {
    let effective = match resolve(catalogue, inputs, env) {
        Ok(effective) => effective,
        Err(error) => return refused("list", error),
    };
    let keys = catalogue
        .settings
        .iter()
        .filter(|setting| group.is_none_or(|group| setting.group == group))
        .map(|setting| ListRow {
            key: setting.key,
            scope: scope_name(setting.scope),
            value_type: type_text(&setting.value_type),
            default: default_text(&setting.default),
            reader: setting.reader,
            values: effective
                .settings
                .iter()
                .filter(|(key, _)| names(setting, key))
                .map(|(key, resolved)| KeyValue {
                    key: key.clone(),
                    value: resolved.value.clone(),
                    layer: Provenance::of(&resolved.winner),
                })
                .collect(),
        })
        .collect();
    success("list", ExitCode::Ok, Listing { keys })
}

impl fmt::Display for Listing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for row in &self.keys {
            for value in &row.values {
                writeln!(
                    f,
                    "{} = {}  [{}]  scope {}; type {}; default {}; reader {}",
                    value.key,
                    literal(value.value.as_ref()),
                    value.layer,
                    row.scope,
                    row.value_type,
                    row.default,
                    row.reader
                )?;
            }
        }
        Ok(())
    }
}

const fn scope_name(scope: Scope) -> &'static str {
    match scope {
        Scope::Repo => "repo",
        Scope::User => "user",
        Scope::Personal => "personal",
        Scope::Guarded => "guarded",
    }
}

fn type_text(value_type: &ValueType) -> String {
    match value_type {
        ValueType::Bool => "bool".to_owned(),
        ValueType::Integer { min, max: None } => format!("integer at least {min}"),
        ValueType::Integer {
            min,
            max: Some(max),
        } => format!("integer {min} to {max}"),
        ValueType::Choice(choices) => format!("one of {}", choices.join(", ")),
        ValueType::ProviderChoice { claude, codex } => format!(
            "one of {} for claude; one of {} for codex",
            claude.join(", "),
            codex.join(", ")
        ),
        ValueType::ChoiceList(choices) => format!("list of {}", choices.join(", ")),
        ValueType::SchemaVersion => "schema version \"<N>.0\"".to_owned(),
        ValueType::ProjectCode => "project code".to_owned(),
        ValueType::OperatorKey => "operator principal OP-<NNNN>".to_owned(),
        ValueType::Text { max_chars } => format!("string of at most {max_chars} characters"),
        ValueType::BranchName => "branch name".to_owned(),
        ValueType::DirectoryPath => "directory path".to_owned(),
        ValueType::ModelIds => "list of model ids".to_owned(),
        ValueType::HostPatterns => "list of host patterns".to_owned(),
        ValueType::Profiles => "list of rule profile ids".to_owned(),
        ValueType::RoleTools => "map of role to tool names".to_owned(),
        ValueType::Routes => "map of route selector to routes".to_owned(),
        ValueType::Fallback => "fallback {on, to}".to_owned(),
        ValueType::LimitScales => "map of limit label to scale".to_owned(),
        ValueType::PriceOverrides => "map of model id to price override".to_owned(),
    }
}

fn default_text(default: &DefaultValue) -> String {
    let or_unset = |literal: Option<&str>| literal.unwrap_or("unset").to_owned();
    match default {
        DefaultValue::Unset => "unset".to_owned(),
        DefaultValue::Literal(literal) => (*literal).to_owned(),
        DefaultValue::PerProvider { claude, codex } => format!(
            "{} for claude; {} for codex",
            or_unset(*claude),
            or_unset(*codex)
        ),
        DefaultValue::Derived(how) => format!("derived: {how}"),
    }
}

// ---------------------------------------------------------------------------
// get

/// The result of `config get`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Got {
    /// The key asked for.
    pub key: String,
    /// The effective value; `None` when it is unset.
    pub value: Option<Value>,
}

/// Returns the effective value of `key`.
///
/// `key` is a dotted key, `<p>` spelled out, such as
/// `accounts.claude.auth`. `inputs` and `env` are as for [`list`].
///
/// Returns the value with exit 0, or a refusal with exit 2 for a key the
/// catalogue does not hold, naming the nearest key it does, or when a
/// layer file does not load.
#[must_use]
pub fn get(
    catalogue: &Catalogue<'_>,
    inputs: &LayerInputs<'_>,
    env: &BTreeMap<String, String>,
    key: &str,
) -> Outcome<Got> {
    let effective = match resolve(catalogue, inputs, env) {
        Ok(effective) => effective,
        Err(error) => return refused("get", error),
    };
    match effective.settings.get(key) {
        Some(resolved) => success(
            "get",
            ExitCode::Ok,
            Got {
                key: key.to_owned(),
                value: resolved.value.clone(),
            },
        ),
        None => refused("get", unknown_key(key, &effective)),
    }
}

/// The value alone: a string without its quotes, any other value as its
/// TOML literal, and `unset` for an unset key.
impl fmt::Display for Got {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.value {
            Some(Value::String(text)) => writeln!(f, "{text}"),
            value => writeln!(f, "{}", literal(value.as_ref())),
        }
    }
}

// ---------------------------------------------------------------------------
// explain

/// The result of `config explain`.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Explanation {
    /// The key asked for.
    pub key: String,
    /// The effective value; `None` when it is unset.
    pub value: Option<Value>,
    /// The layer whose value won.
    pub winner: Provenance,
    /// Every lower value the winner replaced, lowest layer first.
    pub overridden: Vec<LayerValue>,
    /// For a guarded key, the outcome of each repository and local value.
    pub ratchet: Vec<RatchetRow>,
    /// The repository's value of a guarded key when it is looser than the
    /// value that applies, and so is not applied.
    pub recommendation: Option<LayerValue>,
    /// The function that reads the key.
    pub reader: &'static str,
}

/// What the ratchet did with one repository or local value of a guarded
/// key.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct RatchetRow {
    /// Where the value comes from.
    pub layer: Provenance,
    /// The value as the layer wrote it.
    pub value: Value,
    /// Whether it applied.
    pub outcome: Ratchet,
}

/// The outcome of a repository or local value of a guarded key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ratchet {
    /// The same as or stricter than the value below it: applied.
    Applied,
    /// Looser than the value below it: not applied.
    HeldLooser,
}

/// Explains how `key` resolved: the winning value and layer with its file
/// and line, every overridden value, the ratchet outcome of a guarded key,
/// the repository's recommendation and the reader. An overriding
/// environment variable is named as layer `env`.
///
/// `key`, `inputs` and `env` are as for [`get`].
///
/// Returns the explanation with exit 0, or a refusal with exit 2 for a key
/// the catalogue does not hold or when a layer file does not load.
#[must_use]
pub fn explain(
    catalogue: &Catalogue<'_>,
    inputs: &LayerInputs<'_>,
    env: &BTreeMap<String, String>,
    key: &str,
) -> Outcome<Explanation> {
    let effective = match resolve(catalogue, inputs, env) {
        Ok(effective) => effective,
        Err(error) => return refused("explain", error),
    };
    let setting = catalogue
        .settings
        .iter()
        .find(|setting| names(setting, key));
    let Some((resolved, setting)) = effective.settings.get(key).zip(setting) else {
        return refused("explain", unknown_key(key, &effective));
    };
    let ratchet = resolved
        .ratchet
        .iter()
        .map(|step| RatchetRow {
            layer: Provenance::of(&step.setter.source),
            value: step.setter.value.clone(),
            outcome: match step.outcome {
                RatchetOutcome::Applied => Ratchet::Applied,
                RatchetOutcome::HeldLooser => Ratchet::HeldLooser,
            },
        })
        .collect();
    let recommendation = resolved
        .ratchet
        .iter()
        .find(|step| {
            step.outcome == RatchetOutcome::HeldLooser
                && matches!(step.setter.source, Source::Repository(_))
        })
        .map(|step| LayerValue::of(&step.setter));
    success(
        "explain",
        ExitCode::Ok,
        Explanation {
            key: key.to_owned(),
            value: resolved.value.clone(),
            winner: Provenance::of(&resolved.winner),
            overridden: resolved.overridden.iter().map(LayerValue::of).collect(),
            ratchet,
            recommendation,
            reader: setting.reader,
        },
    )
}

impl fmt::Display for Explanation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "{} = {}", self.key, literal(self.value.as_ref()))?;
        writeln!(f, "  winner      {}", self.winner)?;
        for lower in &self.overridden {
            writeln!(f, "  overridden  {} {}", lower.layer, lower.value)?;
        }
        for step in &self.ratchet {
            let place = step.layer.place();
            match (step.layer.layer, step.outcome) {
                (LayerName::Repository, Ratchet::HeldLooser) => writeln!(
                    f,
                    "  repository recommends {} ({place}): looser, not applied",
                    step.value
                )?,
                (layer, Ratchet::HeldLooser) => writeln!(
                    f,
                    "  ratchet     {} {} ({place}): looser, not applied",
                    layer.as_str(),
                    step.value
                )?,
                (layer, Ratchet::Applied) => writeln!(
                    f,
                    "  ratchet     {} {} ({place}): applied",
                    layer.as_str(),
                    step.value
                )?,
            }
        }
        writeln!(f, "  reader      {}", self.reader)
    }
}

// ---------------------------------------------------------------------------
// check

/// The result of `config check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckReport {
    /// Every finding over all layers: first each file's refusals in the
    /// order user, repository, local, then the renamed keys, then the
    /// guarded values the ratchet held.
    pub findings: Vec<Finding>,
}

/// One finding of `config check`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Finding {
    /// What was found.
    pub code: FindingCode,
    /// The finding in one sentence, starting with its code.
    pub message: String,
    /// The file label.
    pub file: String,
    /// The 1-based line, when known.
    pub line: Option<usize>,
}

/// The kind of a finding: a refusal code of the loader, a renamed key, or
/// a guarded value held by the ratchet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindingCode {
    /// A refusal the loader raises for the file, with its error code.
    Refused(ErrorCode),
    /// `config_key_renamed`: a renamed key, loaded under its new name.
    Renamed,
    /// `config_ratchet_held_looser`: a repository or local value of a
    /// guarded key that is looser than the value below it, so it is not
    /// applied.
    HeldLooser,
}

impl FindingCode {
    /// Returns the snake-case name the wire carries.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Refused(code) => code.as_str(),
            Self::Renamed => "config_key_renamed",
            Self::HeldLooser => "config_ratchet_held_looser",
        }
    }
}

impl Serialize for FindingCode {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl fmt::Display for CheckReport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.findings.is_empty() {
            return writeln!(f, "no findings");
        }
        for finding in &self.findings {
            match finding.line {
                Some(line) => writeln!(f, "{}:{line}: {}", finding.file, finding.message)?,
                None => writeln!(f, "{}: {}", finding.file, finding.message)?,
            }
        }
        Ok(())
    }
}

/// Where a loader refusal points.
struct Located<'e> {
    file: &'e str,
    line: Option<usize>,
    key: Option<&'e str>,
}

fn locate(error: &LoadError) -> Located<'_> {
    match error {
        LoadError::FeatureRefused { file, line, .. } => Located {
            file,
            line: Some(*line),
            key: None,
        },
        LoadError::LayerRefused {
            key, file, line, ..
        }
        | LoadError::UnknownKey {
            key, file, line, ..
        }
        | LoadError::KeyRetired {
            key, file, line, ..
        } => Located {
            file,
            line: Some(*line),
            key: Some(key),
        },
        LoadError::Invalid { file, line, .. } => Located {
            file,
            line: *line,
            key: None,
        },
    }
}

/// Validates every layer file and reports every finding: unknown, renamed
/// and retired keys, keys in a layer their scope excludes, TOML features
/// outside the subset, values that fail their type, and repository or
/// local values of guarded keys that the ratchet holds as looser.
///
/// The loader stops at a file's first refusal, so each file is loaded
/// alone and, after each refusal of a key or a TOML feature, again with
/// the refused line blanked, until it loads. A file that is not TOML or
/// holds a value that fails its type yields that one last finding and
/// takes no part in the ratchet. An unknown table left empty by blanking
/// the unknown keys below it is not reported again.
///
/// Returns the report with exit 0 when it holds no finding and exit 2
/// otherwise.
#[must_use]
pub fn check(catalogue: &Catalogue<'_>, inputs: &LayerInputs<'_>) -> Outcome<CheckReport> {
    let mut findings = Vec::new();
    let LayerInputs {
        user,
        repository,
        local,
    } = *inputs;
    let user = user.and_then(|input| {
        check_file(
            catalogue,
            input,
            |user| LayerInputs {
                user: Some(user),
                ..LayerInputs::default()
            },
            |Layers { user, .. }| user,
            &mut findings,
        )
    });
    let repository = repository.and_then(|input| {
        check_file(
            catalogue,
            input,
            |repository| LayerInputs {
                repository: Some(repository),
                ..LayerInputs::default()
            },
            |Layers { repository, .. }| repository,
            &mut findings,
        )
    });
    let local = local.and_then(|input| {
        check_file(
            catalogue,
            input,
            |local| LayerInputs {
                local: Some(local),
                ..LayerInputs::default()
            },
            |Layers { local, .. }| local,
            &mut findings,
        )
    });
    let renamed = user
        .iter()
        .map(|file| (&file.file, &file.renamed))
        .chain(repository.iter().map(|file| (&file.file, &file.renamed)))
        .chain(local.iter().map(|file| (&file.file, &file.renamed)));
    for (file, keys) in renamed {
        findings.extend(keys.iter().map(|key| Finding {
            code: FindingCode::Renamed,
            message: key.to_string(),
            file: file.clone(),
            line: Some(key.line),
        }));
    }
    // No environment variable overrides a guarded key, so the ratchet is
    // the same under any environment.
    let layers = Layers {
        user,
        repository,
        local,
    };
    let effective = merge::resolve(catalogue, &layers, &BTreeMap::new());
    for (key, resolved) in &effective.settings {
        for step in &resolved.ratchet {
            if step.outcome != RatchetOutcome::HeldLooser {
                continue;
            }
            let layer = Provenance::of(&step.setter.source);
            findings.push(Finding {
                code: FindingCode::HeldLooser,
                message: format!(
                    "{}: {key} = {} in the {} file is looser than {} and is not applied",
                    FindingCode::HeldLooser.as_str(),
                    step.setter.value,
                    layer.layer.as_str(),
                    literal(resolved.value.as_ref())
                ),
                file: layer.file.unwrap_or_default(),
                line: layer.line,
            });
        }
    }
    let exit = if findings.is_empty() {
        ExitCode::Ok
    } else {
        ExitCode::ValidationError
    };
    success("check", exit, CheckReport { findings })
}

/// Loads one layer file alone, recording each refusal as a finding and
/// blanking the line of each refused key or feature, until the file loads.
/// Returns `None` after a refusal of the file's text or values, which
/// blanking cannot clear.
fn check_file<T>(
    catalogue: &Catalogue<'_>,
    input: LayerText<'_>,
    place: fn(LayerText<'_>) -> LayerInputs<'_>,
    take: fn(Layers) -> Option<LoadedFile<T>>,
    findings: &mut Vec<Finding>,
) -> Option<LoadedFile<T>> {
    let mut text = input.text.to_owned();
    let mut unknown: Vec<String> = Vec::new();
    loop {
        let current = LayerText {
            file: input.file,
            text: &text,
        };
        let error = match load::layers(catalogue, &place(current)) {
            Ok(layers) => return take(layers),
            Err(error) => error,
        };
        let located = locate(&error);
        let shadowed = matches!(error, LoadError::UnknownKey { .. })
            && located.key.is_some_and(|key| {
                let below = format!("{key}.");
                unknown.iter().any(|found| found.starts_with(&below))
            });
        if !shadowed {
            if let (LoadError::UnknownKey { .. }, Some(key)) = (&error, located.key) {
                unknown.push(key.to_owned());
            }
            findings.push(Finding {
                code: FindingCode::Refused(error.code()),
                message: error.to_string(),
                file: located.file.to_owned(),
                line: located.line,
            });
        }
        // A value that fails its type comes last, after every key of the
        // file has passed, and a parse failure leaves no tree to walk.
        if matches!(error, LoadError::Invalid { .. }) {
            return None;
        }
        text = blank_line(&text, located.line?)?;
    }
}

/// Returns `text` with its 1-based line `line` emptied, or `None` when that
/// line does not exist or is blank already.
fn blank_line(text: &str, line: usize) -> Option<String> {
    let mut lines: Vec<&str> = text.split('\n').collect();
    let target = lines.get_mut(line.checked_sub(1)?)?;
    if target.trim().is_empty() {
        return None;
    }
    *target = "";
    Some(lines.join("\n"))
}

// ---------------------------------------------------------------------------
// schema

/// The configuration file whose schema `config schema` prints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileScope {
    /// The user file.
    User,
    /// The repository file `.ea/config.toml`.
    Repo,
    /// The local file `.ea/local/config.toml`.
    Local,
}

/// Returns the JSON Schema of the file `scope` names, generated from its
/// closed model. Rendered by [`eawf_model::schema::render`], it is the
/// release asset `config.schema.json` of that scope; the verb exits 0.
#[must_use]
pub fn schema(scope: FileScope) -> Schema {
    let generator = SchemaGenerator::default();
    match scope {
        FileScope::User => generator.into_root_schema_for::<UserFile>(),
        FileScope::Repo => generator.into_root_schema_for::<RepositoryFile>(),
        FileScope::Local => generator.into_root_schema_for::<LocalFile>(),
    }
}
