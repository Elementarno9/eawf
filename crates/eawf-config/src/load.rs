//! Reading the configuration layer files: the user file, the repository
//! file `.ea/config.toml` and the local file `.ea/local/config.toml`. The
//! built-in layer is the catalogue itself, so it is never read.
//!
//! A file is parsed twice. `toml_edit` keeps the written form (inline or
//! standard table, array of tables, key spans), which the subset and key
//! checks need; `toml`'s spanned tree feeds the closed serde model, so a
//! value that fails its type still names its line.

use std::borrow::Cow;
use std::fmt;
use std::ops::Range;

use serde::de::DeserializeOwned;
use toml::Spanned;
use toml::de::{DeTable, DeValue};
use toml_edit::{Item, TableLike, Value};

use crate::catalogue::{Catalogue, Layer, Renamed, Retired, Scope, Setting};
use crate::model::{LocalFile, RepositoryFile, UserFile};
use eawf_model::error::ErrorCode;

/// The values a `<p>` segment of a catalogue key stands for.
const PROVIDERS: [&str; 2] = ["claude", "codex"];

/// The user file key that holds the `projects.<CODE>` tables.
const PROJECTS: &str = "projects";

/// Returns the store format the repository file declares in its
/// `schema_version`, N of `"<N>.0"`, which the store format check owns.
#[must_use]
pub fn store_format(file: &RepositoryFile) -> u32 {
    file.schema_version.format()
}

/// The text of one layer file and the label that names it in every
/// refusal and origin, such as `.ea/config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayerText<'a> {
    /// The label of the file.
    pub file: &'a str,
    /// The file's contents.
    pub text: &'a str,
}

/// The layer files the caller found; a file that does not exist is `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayerInputs<'a> {
    /// The user file.
    pub user: Option<LayerText<'a>>,
    /// The repository file.
    pub repository: Option<LayerText<'a>>,
    /// The local file.
    pub local: Option<LayerText<'a>>,
}

/// The loaded layer files, each present when its input was.
#[derive(Debug, Clone, PartialEq)]
pub struct Layers {
    /// The user file.
    pub user: Option<LoadedFile<UserFile>>,
    /// The repository file.
    pub repository: Option<LoadedFile<RepositoryFile>>,
    /// The local file.
    pub local: Option<LoadedFile<LocalFile>>,
}

/// One loaded file: its closed model and where each value was written.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedFile<T> {
    /// The label the caller passed.
    pub file: String,
    /// The parsed file.
    pub model: T,
    /// Every catalogue key the file sets, in file order.
    pub origins: Vec<Origin>,
    /// The renamed keys the file sets, each loaded under its new name.
    pub renamed: Vec<RenamedKey>,
}

/// Where a key's value was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Origin {
    /// The key under the name it loads as, prefixed with `projects.<CODE>.`
    /// inside a `projects` table of the user file.
    pub key: String,
    /// The 1-based line of the key.
    pub line: usize,
}

/// A renamed key found in a file, shown as `config_key_renamed old -> new`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenamedKey {
    /// The key as written.
    pub old: String,
    /// The key it loaded as.
    pub new: String,
    /// The release that renamed it.
    pub since: &'static str,
    /// The 1-based line of the key.
    pub line: usize,
}

impl fmt::Display for RenamedKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "config_key_renamed {} -> {}", self.old, self.new)
    }
}

/// A TOML feature outside the configuration subset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TomlFeature {
    /// A local date such as `2026-11-10`.
    Date,
    /// A local time such as `07:30:00`.
    Time,
    /// A date with a time, with or without an offset.
    DateTime,
    /// An inline table whose braces are on different lines.
    MultiLineInlineTable,
    /// An array that holds an inline table; a list of records is written
    /// as an array of tables instead.
    ArrayOfInlineTables,
}

impl fmt::Display for TomlFeature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Date => "date",
            Self::Time => "time",
            Self::DateTime => "date-time",
            Self::MultiLineInlineTable => "inline table spanning several lines",
            Self::ArrayOfInlineTables => "array of inline tables",
        })
    }
}

/// Why a layer file did not load. Every variant exits 2.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LoadError {
    /// The file uses a TOML feature outside the subset.
    #[error("config_toml_feature_refused: {feature} at {file}:{line}")]
    FeatureRefused {
        /// The refused feature.
        feature: TomlFeature,
        /// The file label.
        file: String,
        /// The 1-based line where the feature starts.
        line: usize,
    },
    /// The file sets a key in a layer its scope excludes.
    #[error("config_layer_refused: {key} may not be set in {file} (scope {})", scope_name(*scope))]
    LayerRefused {
        /// The key as written.
        key: String,
        /// The file label.
        file: String,
        /// The 1-based line of the key.
        line: usize,
        /// The key's scope.
        scope: Scope,
    },
    /// The file sets a key the catalogue does not hold.
    #[error(
        "schema_validation_failed: {key} is not a configuration key at {file}:{line}{}",
        nearest.as_ref().map_or_else(String::new, |nearest| format!("; nearest valid key: {nearest}"))
    )]
    UnknownKey {
        /// The key as written, down to its first value.
        key: String,
        /// The file label.
        file: String,
        /// The 1-based line of the key.
        line: usize,
        /// The catalogue key closest to it; `None` only for an empty
        /// catalogue.
        nearest: Option<String>,
    },
    /// The file sets a retired key.
    #[error(
        "config_key_retired: {key} was removed in {since}: {reason}; run eawf config check --fix"
    )]
    KeyRetired {
        /// The key as written.
        key: String,
        /// The file label.
        file: String,
        /// The 1-based line of the key.
        line: usize,
        /// The release that removed it.
        since: &'static str,
        /// Why it was removed.
        reason: &'static str,
    },
    /// The file is not TOML, or a value fails its type: a wrong type, a
    /// value out of range, a missing `schema_version` or `project.code`, or
    /// a `schema_version` the file does not admit.
    #[error("schema_validation_failed: {file}{} {message}", line.map_or_else(String::new, |line| format!(":{line}")))]
    Invalid {
        /// The file label.
        file: String,
        /// The 1-based line of the fault, when the parser knows it.
        line: Option<usize>,
        /// The parser's description of the fault.
        message: String,
    },
}

impl LoadError {
    /// Returns the refusal code the error carries.
    #[must_use]
    pub const fn code(&self) -> ErrorCode {
        match self {
            Self::FeatureRefused { .. } => ErrorCode::ConfigTomlFeatureRefused,
            Self::LayerRefused { .. } => ErrorCode::ConfigLayerRefused,
            Self::KeyRetired { .. } => ErrorCode::ConfigKeyRetired,
            Self::UnknownKey { .. } | Self::Invalid { .. } => ErrorCode::SchemaValidationFailed,
        }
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

/// Loads each layer file the caller found against `catalogue`.
///
/// Each file is checked in this order: the TOML subset, then every key
/// against the catalogue (retired, renamed, unknown, outside its scope's
/// layers), then the closed model of its layer, which holds the type,
/// range and `schema_version` rules. `${VAR}` in a value is never expanded.
///
/// # Errors
///
/// Returns the first refusal of the user file, then of the repository
/// file, then of the local file: [`LoadError::FeatureRefused`],
/// [`LoadError::KeyRetired`], [`LoadError::UnknownKey`],
/// [`LoadError::LayerRefused`] or [`LoadError::Invalid`].
pub fn layers(catalogue: &Catalogue<'_>, inputs: &LayerInputs<'_>) -> Result<Layers, LoadError> {
    Ok(Layers {
        user: inputs
            .user
            .map(|input| load_file(catalogue, input, Layer::User))
            .transpose()?,
        repository: inputs
            .repository
            .map(|input| load_file(catalogue, input, Layer::Repository))
            .transpose()?,
        local: inputs
            .local
            .map(|input| load_file(catalogue, input, Layer::Local))
            .transpose()?,
    })
}

fn load_file<T: DeserializeOwned>(
    catalogue: &Catalogue<'_>,
    input: LayerText<'_>,
    layer: Layer,
) -> Result<LoadedFile<T>, LoadError> {
    let invalid = |span: Option<Range<usize>>, message: &str| LoadError::Invalid {
        file: input.file.to_owned(),
        line: span.map(|span| line_at(input.text, span.start)),
        message: message.to_owned(),
    };
    let document = toml_edit::Document::parse(input.text)
        .map_err(|error| invalid(error.span(), error.message()))?;
    if let Some((feature, offset)) = refused_feature(input.text, document.as_item()) {
        return Err(LoadError::FeatureRefused {
            feature,
            file: input.file.to_owned(),
            line: line_at(input.text, offset),
        });
    }
    let mut keys = KeyCheck {
        catalogue,
        input,
        origins: Vec::new(),
        renamed: Vec::new(),
    };
    keys.table(document.as_table(), layer, "", "")?;
    let mut tree =
        DeTable::parse(input.text).map_err(|error| invalid(error.span(), error.message()))?;
    for renamed in &keys.renamed {
        rename(tree.get_mut(), &renamed.old, &renamed.new);
    }
    let model = T::deserialize(toml::de::Deserializer::from(tree))
        .map_err(|error| invalid(error.span(), error.message()))?;
    Ok(LoadedFile {
        file: input.file.to_owned(),
        model,
        origins: keys.origins,
        renamed: keys.renamed,
    })
}

/// Returns the 1-based line of the byte `offset` of `text`.
fn line_at(text: &str, offset: usize) -> usize {
    text.as_bytes()
        .iter()
        .take(offset)
        .filter(|byte| **byte == b'\n')
        .count()
        + 1
}

/// Returns the first feature outside the subset and the byte offset where
/// it starts.
fn refused_feature(text: &str, item: &Item) -> Option<(TomlFeature, usize)> {
    match item {
        Item::None => None,
        Item::Value(value) => refused_value(text, value),
        Item::Table(table) => table
            .iter()
            .find_map(|(_, item)| refused_feature(text, item)),
        Item::ArrayOfTables(tables) => tables.iter().find_map(|table| {
            table
                .iter()
                .find_map(|(_, item)| refused_feature(text, item))
        }),
    }
}

fn refused_value(text: &str, value: &Value) -> Option<(TomlFeature, usize)> {
    let start = value.span().map_or(0, |span| span.start);
    match value {
        Value::String(_) | Value::Integer(_) | Value::Float(_) | Value::Boolean(_) => None,
        Value::Datetime(datetime) => {
            let datetime = datetime.value();
            let feature = match (datetime.date, datetime.time) {
                (Some(_), Some(_)) => TomlFeature::DateTime,
                (Some(_), None) => TomlFeature::Date,
                (None, _) => TomlFeature::Time,
            };
            Some((feature, start))
        }
        Value::InlineTable(table) => {
            let multi_line = table
                .span()
                .and_then(|span| text.get(span))
                .is_some_and(|written| written.contains('\n'));
            if multi_line {
                Some((TomlFeature::MultiLineInlineTable, start))
            } else {
                table
                    .iter()
                    .find_map(|(_, value)| refused_value(text, value))
            }
        }
        Value::Array(array) => {
            if array.iter().any(Value::is_inline_table) {
                Some((TomlFeature::ArrayOfInlineTables, start))
            } else {
                array.iter().find_map(|value| refused_value(text, value))
            }
        }
    }
}

/// The key walk of one file: refuses retired, unknown and out-of-layer
/// keys, and records the origin of every key and each renamed key.
struct KeyCheck<'c, 'a> {
    catalogue: &'c Catalogue<'a>,
    input: LayerText<'c>,
    origins: Vec<Origin>,
    renamed: Vec<RenamedKey>,
}

/// What a dotted path names in the catalogue.
enum Entry<'c> {
    /// A key, whose value the closed model checks.
    Setting(&'c Setting),
    /// A retired key.
    Retired(&'c Retired),
    /// A renamed key and the key it loads as.
    Renamed(&'c Renamed, &'c Setting),
    /// A table on the way to a key.
    Prefix,
    /// Nothing.
    Unknown,
}

impl<'c, 'a: 'c> KeyCheck<'c, 'a> {
    /// Checks every key of `table`.
    ///
    /// `root` is `projects.<CODE>.` inside a `projects` table and empty
    /// otherwise; `path` is the catalogue path of `table`, empty at the
    /// root of a file or a `projects` table.
    fn table(
        &mut self,
        table: &dyn TableLike,
        layer: Layer,
        root: &str,
        path: &str,
    ) -> Result<(), LoadError> {
        for (name, item) in table.iter() {
            let line = self.line(table, name, item);
            let key = join(path, name);
            if layer == Layer::User && key == PROJECTS {
                self.projects(item)?;
                continue;
            }
            match self.entry(&key) {
                Entry::Setting(setting) => {
                    self.admit(setting, layer, &format!("{root}{key}"), line)?
                }
                Entry::Retired(retired) => {
                    return Err(LoadError::KeyRetired {
                        key: format!("{root}{key}"),
                        file: self.input.file.to_owned(),
                        line,
                        since: retired.since,
                        reason: retired.reason,
                    });
                }
                Entry::Renamed(renamed, setting) => {
                    self.admit(setting, layer, &format!("{root}{}", renamed.new), line)?;
                    self.renamed.push(RenamedKey {
                        old: format!("{root}{key}"),
                        new: format!("{root}{}", renamed.new),
                        since: renamed.since,
                        line,
                    });
                }
                // A prefix holding a plain value is a type fault the closed
                // model reports with its line.
                Entry::Prefix => {
                    if let Some(inner) = item.as_table_like() {
                        self.table(inner, layer, root, &key)?;
                    }
                }
                Entry::Unknown => {
                    let (written, line) = self.first_leaf(&key, item, line);
                    return Err(LoadError::UnknownKey {
                        key: format!("{root}{written}"),
                        file: self.input.file.to_owned(),
                        line,
                        nearest: self.nearest(&written),
                    });
                }
            }
        }
        Ok(())
    }

    /// Checks each `projects.<CODE>` table of the user file; the closed
    /// model checks the codes.
    fn projects(&mut self, item: &Item) -> Result<(), LoadError> {
        let Some(projects) = item.as_table_like() else {
            return Ok(());
        };
        for (code, project) in projects.iter() {
            if let Some(project) = project.as_table_like() {
                self.table(project, Layer::Project, &format!("{PROJECTS}.{code}."), "")?;
            }
        }
        Ok(())
    }

    /// Records `key` when `layer` may hold `setting`.
    fn admit(
        &mut self,
        setting: &Setting,
        layer: Layer,
        key: &str,
        line: usize,
    ) -> Result<(), LoadError> {
        if !setting.layers.contains(&layer) {
            return Err(LoadError::LayerRefused {
                key: key.to_owned(),
                file: self.input.file.to_owned(),
                line,
                scope: setting.scope,
            });
        }
        self.origins.push(Origin {
            key: key.to_owned(),
            line,
        });
        Ok(())
    }

    fn entry(&self, key: &str) -> Entry<'c> {
        let catalogue: &'c Catalogue<'a> = self.catalogue;
        if let Some(setting) = catalogue.settings.iter().find(|s| is_key(s.key, key)) {
            return Entry::Setting(setting);
        }
        if let Some(retired) = catalogue.retired.iter().find(|r| r.key == key) {
            return Entry::Retired(retired);
        }
        if let Some(renamed) = catalogue.renamed.iter().find(|r| r.old == key)
            && let Some(setting) = catalogue
                .settings
                .iter()
                .find(|s| is_key(s.key, renamed.new))
        {
            return Entry::Renamed(renamed, setting);
        }
        let mut known = catalogue
            .settings
            .iter()
            .map(|s| s.key)
            .chain(catalogue.retired.iter().map(|r| r.key))
            .chain(catalogue.renamed.iter().map(|r| r.old));
        if known.any(|pattern| is_prefix(pattern, key)) {
            Entry::Prefix
        } else {
            Entry::Unknown
        }
    }

    /// Returns the line of `name` in `table`, or of its value when the key
    /// carries no position.
    fn line(&self, table: &dyn TableLike, name: &str, item: &Item) -> usize {
        let span = table
            .key(name)
            .and_then(toml_edit::Key::span)
            .or_else(|| item.span());
        span.map_or(1, |span| line_at(self.input.text, span.start))
    }

    /// Follows the first entry of each table below an unknown key, so the
    /// refusal names the dotted key as written, such as `foo.bar`.
    fn first_leaf(&self, key: &str, item: &Item, line: usize) -> (String, usize) {
        let Some(table) = item.as_table_like() else {
            return (key.to_owned(), line);
        };
        match table.iter().next() {
            Some((name, inner)) => {
                let inner_line = self.line(table, name, inner);
                self.first_leaf(&join(key, name), inner, inner_line)
            }
            None => (key.to_owned(), line),
        }
    }

    /// Returns the catalogue key with the smallest edit distance to `key`,
    /// each `<p>` key spelled out per provider.
    fn nearest(&self, key: &str) -> Option<String> {
        self.catalogue
            .settings
            .iter()
            .flat_map(|setting| spelled_out(setting.key))
            .min_by_key(|candidate| edit_distance(candidate, key))
    }
}

fn join(path: &str, name: &str) -> String {
    if path.is_empty() {
        name.to_owned()
    } else {
        format!("{path}.{name}")
    }
}

fn segment_matches(pattern: &str, segment: &str) -> bool {
    pattern == segment || (pattern == "<p>" && PROVIDERS.contains(&segment))
}

/// Whether `key` is the catalogue key `pattern`.
pub(crate) fn is_key(pattern: &str, key: &str) -> bool {
    pattern.split('.').count() == key.split('.').count()
        && pattern
            .split('.')
            .zip(key.split('.'))
            .all(|(p, k)| segment_matches(p, k))
}

/// Whether `key` is a table on the way to the catalogue key `pattern`.
fn is_prefix(pattern: &str, key: &str) -> bool {
    pattern.split('.').count() > key.split('.').count()
        && pattern
            .split('.')
            .zip(key.split('.'))
            .all(|(p, k)| segment_matches(p, k))
}

fn spelled_out(pattern: &str) -> Vec<String> {
    if pattern.contains("<p>") {
        PROVIDERS
            .iter()
            .map(|provider| pattern.replace("<p>", provider))
            .collect()
    } else {
        vec![pattern.to_owned()]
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

/// Moves the value at the dotted path `old` to `new`, dropping tables the
/// move leaves empty, so the closed model sees only the new name.
fn rename(table: &mut DeTable<'_>, old: &str, new: &str) {
    let old: Vec<&str> = old.split('.').collect();
    if let Some((span, value)) = take(table, &old) {
        let new: Vec<&str> = new.split('.').collect();
        put(table, &new, &span, value);
    }
}

fn take<'i>(
    table: &mut DeTable<'i>,
    path: &[&str],
) -> Option<(Range<usize>, Spanned<DeValue<'i>>)> {
    let (first, rest) = path.split_first()?;
    if rest.is_empty() {
        return table
            .remove_entry(*first)
            .map(|(key, value)| (key.span(), value));
    }
    let DeValue::Table(inner) = table.get_mut(*first)?.get_mut() else {
        return None;
    };
    let taken = take(inner, rest);
    if inner.is_empty() {
        table.remove(*first);
    }
    taken
}

fn put<'i>(
    table: &mut DeTable<'i>,
    path: &[&str],
    span: &Range<usize>,
    value: Spanned<DeValue<'i>>,
) {
    let Some((first, rest)) = path.split_first() else {
        return;
    };
    let key = Spanned::new(span.clone(), Cow::Owned((*first).to_owned()));
    if rest.is_empty() {
        table.insert(key, value);
        return;
    }
    let inner = table
        .entry(key)
        .or_insert_with(|| Spanned::new(span.clone(), DeValue::Table(DeTable::new())));
    if let DeValue::Table(inner) = inner.get_mut() {
        put(inner, rest, span, value);
    }
}
