//! The rules that explain a difference before it is counted: the mapping
//! of merged and renamed operations (spec 10 item 3, `mapping.json`) and
//! the intended-difference rows (item 4, `intended.jsonl`), both read from
//! the corpus folder beside `corpus/`.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::corpus::CorpusError;
use super::normalise::remove;
use super::report::Change;

/// The file of mapping entries in a corpus folder.
const MAPPING: &str = "mapping.json";

/// The file of intended-difference rows in a corpus folder.
const INTENDED: &str = "intended.jsonl";

/// One mapping entry: a 0.7.4 operation replayed through another name, or
/// with another request or result shape.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub operation_074: String,
    pub rust_operation: String,
    /// The spec 23 row that designs the merge or rename.
    #[serde(rename = "ref")]
    pub reference: String,
    pub fields: Vec<FieldRule>,
}

/// One field rule of a mapping entry.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "rule", rename_all = "snake_case", deny_unknown_fields)]
pub enum FieldRule {
    /// The Rust request carries `value` at `path`; `{exchange}` in a string
    /// value is the primary exchange id.
    Set { path: String, value: Value },
    /// The field at `path` is named `to` on the Rust side; missing objects
    /// on a dotted `to` are created.
    Rename { path: String, to: String },
    /// The CLI words `from` become `to` at their first occurrence in
    /// `cli.argv`.
    Argv {
        path: String,
        from: Vec<String>,
        to: Vec<String>,
    },
    /// The Rust side does not carry the field at `path`.
    Drop { path: String },
    /// The Rust side carries a field at `path` that 0.7.4 lacks.
    Added { path: String },
    /// The values at `path` differ by design.
    Equivalent { path: String },
}

impl FieldRule {
    fn path(&self) -> &str {
        match self {
            Self::Set { path, .. }
            | Self::Rename { path, .. }
            | Self::Argv { path, .. }
            | Self::Drop { path }
            | Self::Added { path }
            | Self::Equivalent { path } => path,
        }
    }

    const fn kind(&self) -> RuleKind {
        match self {
            Self::Set { .. } => RuleKind::Set,
            Self::Rename { .. } => RuleKind::Rename,
            Self::Argv { .. } => RuleKind::Argv,
            Self::Drop { .. } => RuleKind::Drop,
            Self::Added { .. } => RuleKind::Added,
            Self::Equivalent { .. } => RuleKind::Equivalent,
        }
    }
}

/// The name of a field rule, as the report lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleKind {
    Set,
    Rename,
    Argv,
    Drop,
    Added,
    Equivalent,
}

/// One rule a mapping entry applied to an exchange.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Declared {
    pub path: String,
    pub rule: RuleKind,
    #[serde(rename = "ref")]
    pub reference: String,
}

/// One row of `intended.jsonl`: a difference designed by a spec section,
/// a ruling or a Decision.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntendedRow {
    /// The pattern of the 0.7.4 operations the row covers, `*` standing
    /// for any run of characters inside one dotted part; any operation
    /// when absent.
    pub operation: Option<String>,
    /// The exchange the row covers; any when absent.
    pub exchange: Option<String>,
    /// The path pattern of the differences covered.
    pub path: String,
    /// The one kind of change the row covers, so a row for a dropped or
    /// added field leaves a changed value unexplained; any when absent.
    pub change: Option<Change>,
    #[expect(dead_code, reason = "the reason is for the reader of the file")]
    pub reason: String,
    /// The spec section, ruling or Decision that designs the difference; a
    /// row without one is refused.
    #[serde(rename = "ref")]
    pub reference: Option<String>,
}

/// The mapping entries and intended rows of one corpus folder.
#[derive(Debug, Default)]
pub struct Rules {
    /// The entries by their 0.7.4 operation name.
    pub mapping: BTreeMap<String, Entry>,
    pub intended: Vec<IntendedRow>,
}

impl Rules {
    /// Reads `mapping.json` and `intended.jsonl` of the corpus folder
    /// `corpus`.
    ///
    /// # Errors
    ///
    /// Returns every corpus error found: an unreadable file, a mapping or
    /// row that does not parse into its closed type, two entries for one
    /// operation, and an intended row that names neither an operation nor
    /// an exchange, whose path is blank, or whose `ref` cites no spec
    /// section, ruling or Decision.
    pub fn load(corpus: &Path) -> Result<Self, Vec<CorpusError>> {
        let mut errors = Vec::new();
        let mut mapping = BTreeMap::new();
        let path = corpus.join(MAPPING);
        match fs::read(&path) {
            Err(source) => errors.push(CorpusError::Read {
                path: path.clone(),
                source,
            }),
            Ok(bytes) => match serde_json::from_slice::<Vec<Entry>>(&bytes) {
                Err(source) => errors.push(CorpusError::Mapping {
                    path: path.clone(),
                    source,
                }),
                Ok(entries) => {
                    for entry in entries {
                        if mapping.contains_key(&entry.operation_074) {
                            errors.push(CorpusError::DuplicateEntry {
                                operation: entry.operation_074,
                            });
                        } else {
                            mapping.insert(entry.operation_074.clone(), entry);
                        }
                    }
                }
            },
        }
        let mut intended = Vec::new();
        let path = corpus.join(INTENDED);
        match fs::read_to_string(&path) {
            Err(source) => errors.push(CorpusError::Read {
                path: path.clone(),
                source,
            }),
            Ok(text) => {
                for (number, line) in text.lines().enumerate() {
                    let line_number = number + 1;
                    match serde_json::from_str::<IntendedRow>(line) {
                        Err(source) => errors.push(CorpusError::Intended {
                            path: path.clone(),
                            line: line_number,
                            source,
                        }),
                        Ok(row) if !cites_a_design(row.reference.as_deref()) => {
                            errors.push(CorpusError::IntendedWithoutRef {
                                path: path.clone(),
                                line: line_number,
                            });
                        }
                        Ok(row) if row.path.trim().is_empty() => {
                            errors.push(CorpusError::IntendedWithoutPath {
                                path: path.clone(),
                                line: line_number,
                            });
                        }
                        Ok(row) if row.operation.is_none() && row.exchange.is_none() => {
                            errors.push(CorpusError::IntendedUnscoped {
                                path: path.clone(),
                                line: line_number,
                            });
                        }
                        Ok(row) => intended.push(row),
                    }
                }
            }
        }
        if errors.is_empty() {
            Ok(Self { mapping, intended })
        } else {
            Err(errors)
        }
    }

    /// Finds what covers a difference of kind `change` at `path` of
    /// `exchange`, recorded under the 0.7.4 `operation`: an `added` or
    /// `equivalent` rule among `declared`, else an intended row.
    ///
    /// # Returns
    ///
    /// The `ref` of the covering rule or row; `None` when nothing covers
    /// the path.
    pub fn cover(
        &self,
        declared: &[Declared],
        exchange: &str,
        operation: &str,
        path: &str,
        change: Change,
    ) -> Option<String> {
        let by_mapping = declared.iter().find(|rule| {
            matches!(rule.rule, RuleKind::Added | RuleKind::Equivalent) && covers(&rule.path, path)
        });
        if let Some(rule) = by_mapping {
            return Some(rule.reference.clone());
        }
        self.intended
            .iter()
            .find(|row| {
                row.operation
                    .as_deref()
                    .is_none_or(|pattern| names(pattern, operation))
                    && row.exchange.as_deref().is_none_or(|id| id == exchange)
                    && row.change.is_none_or(|kind| kind == change)
                    && covers(&row.path, path)
            })
            .and_then(|row| row.reference.clone())
    }
}

/// Whether `reference` names a design: one of its citations, separated
/// by `;`, is a spec section (`spec 23 ...`), a ruling (`ruling Z7 ...`)
/// or a Decision (`decision:<slug>`). A replay report, or any other text,
/// only shows the difference.
pub fn cites_a_design(reference: Option<&str>) -> bool {
    reference.is_some_and(|reference| {
        reference.split(';').map(str::trim).any(|citation| {
            let numbered = |prefix: &str, first: fn(&char) -> bool| {
                citation
                    .strip_prefix(prefix)
                    .and_then(|rest| rest.chars().next())
                    .is_some_and(|c| first(&c))
            };
            numbered("spec ", char::is_ascii_digit)
                || numbered("ruling ", char::is_ascii_uppercase)
                || numbered("decision:", char::is_ascii_alphanumeric)
        })
    })
}

/// The 0.7.4 record rewritten into the Rust shape its mapping entry
/// declares.
#[derive(Debug)]
pub struct Mapped {
    pub record: Value,
    /// The Rust operation name; `None` when no entry applied.
    pub rust_operation: Option<String>,
    /// Every rule of the entry, in the order applied.
    pub declared: Vec<Declared>,
}

/// Applies the mapping entry of `record`'s operation, if any: the Rust
/// operation name, then its `set`, `rename`, `drop` and `argv` rules in
/// entry order. `kind` is the index row's label; a `stale` variant's key
/// gains `-stale`.
pub fn apply(record: &Value, rules: &Rules, kind: Option<&str>) -> Mapped {
    let operation = record.get("operation").and_then(Value::as_str);
    let Some(entry) = operation.and_then(|operation| rules.mapping.get(operation)) else {
        return Mapped {
            record: record.clone(),
            rust_operation: None,
            declared: Vec::new(),
        };
    };
    let mut out = record.clone();
    let declare = |path: &str, rule| Declared {
        path: path.to_owned(),
        rule,
        reference: entry.reference.clone(),
    };
    out["operation"] = Value::from(entry.rust_operation.as_str());
    let mut declared = vec![declare("operation", RuleKind::Rename)];
    let rpc_frame = record.get("surface").and_then(Value::as_str) == Some("rpc")
        && record.pointer("/rpc/request").is_some_and(Value::is_object);
    if rpc_frame {
        out["rpc"]["request"]["method"] = Value::from(entry.rust_operation.as_str());
        declared.push(declare("rpc.request.method", RuleKind::Rename));
    }
    for rule in &entry.fields {
        declared.push(declare(rule.path(), rule.kind()));
        match rule {
            FieldRule::Set { path, value } => {
                let value = match value.as_str() {
                    Some(text) if text.contains("{exchange}") => {
                        let primary = record
                            .pointer("/template/of")
                            .or_else(|| record.get("exchange"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let stale = if kind == Some("stale") { "-stale" } else { "" };
                        Value::from(format!("{}{stale}", text.replace("{exchange}", primary)))
                    }
                    _ => value.clone(),
                };
                *slot(&mut out, path) = value;
            }
            FieldRule::Rename { path, to } => {
                let value = take(&mut out, path);
                let parent = path.rsplit_once('.').map_or("", |(parent, _)| parent);
                // A null value is renamed to nothing, as the recorded tools
                // do.
                if let Some(value) = value.filter(|value| !value.is_null())
                    && lookup(&out, parent).is_some_and(Value::is_object)
                {
                    let target = if parent.is_empty() {
                        to.clone()
                    } else {
                        format!("{parent}.{to}")
                    };
                    *slot(&mut out, &target) = value;
                }
            }
            FieldRule::Drop { path } => remove(&mut out, path),
            FieldRule::Argv { from, to, .. } => {
                if let Some(argv) = out.pointer_mut("/cli/argv").and_then(Value::as_array_mut) {
                    replace_words(argv, from, to);
                }
            }
            FieldRule::Added { .. } | FieldRule::Equivalent { .. } => {}
        }
    }
    Mapped {
        record: out,
        rust_operation: Some(entry.rust_operation.clone()),
        declared,
    }
}

/// Whether an `added` rule of `declared` says the Rust request carries a
/// field at `path`.
pub fn adds(declared: &[Declared], path: &str) -> bool {
    declared
        .iter()
        .any(|rule| rule.rule == RuleKind::Added && rule.path == path)
}

/// Replaces the first run of `from` in `argv` with `to`.
fn replace_words(argv: &mut Vec<Value>, from: &[String], to: &[String]) {
    if from.is_empty() || from.len() > argv.len() {
        return;
    }
    let start = (0..=argv.len() - from.len()).find(|start| {
        argv.get(*start..*start + from.len())
            .is_some_and(|window| window.iter().zip(from).all(|(word, want)| word == want))
    });
    if let Some(start) = start {
        let words = to.iter().map(|word| Value::from(word.as_str()));
        argv.splice(start..start + from.len(), words);
    }
}

/// The value at the dotted `path`, if every object on the way exists.
fn lookup<'a>(record: &'a Value, path: &str) -> Option<&'a Value> {
    if path.is_empty() {
        return Some(record);
    }
    path.split('.')
        .try_fold(record, |node, part| node.get(part))
}

/// Removes and returns the value at the dotted `path`.
fn take(record: &mut Value, path: &str) -> Option<Value> {
    let (parent, last) = path.rsplit_once('.').unwrap_or(("", path));
    let mut node = record;
    if !parent.is_empty() {
        for part in parent.split('.') {
            node = node.get_mut(part)?;
        }
    }
    node.as_object_mut()?.remove(last)
}

/// The slot at the dotted `path`, creating every missing object on the
/// way; a value on the way that is not an object is replaced by one.
fn slot<'a>(record: &'a mut Value, path: &str) -> &'a mut Value {
    path.split('.').fold(record, |node, part| {
        if !node.is_object() {
            *node = Value::Object(serde_json::Map::new());
        }
        &mut node[part]
    })
}

/// Whether the operation pattern `pattern` names `operation` whole, `*`
/// standing for any run of characters inside one dotted part.
pub fn names(pattern: &str, operation: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let operation: Vec<char> = operation.chars().collect();
    glob(&pattern, &operation, 0, &|end| end == operation.len())
}

/// Whether the rule path `pattern` covers the difference path `path`: the
/// pattern matches the path itself or one of its ancestors. `[*]` stands
/// for any list index and `*` for any run of characters inside one key.
pub fn covers(pattern: &str, path: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let path: Vec<char> = path.chars().collect();
    glob(&pattern, &path, 0, &|end| {
        matches!(path.get(end), None | Some('.' | '['))
    })
}

/// Matches `pattern` against `path` from `at` and asks `accept` about
/// each position a full match of the pattern ends at.
fn glob(pattern: &[char], path: &[char], at: usize, accept: &dyn Fn(usize) -> bool) -> bool {
    match pattern {
        [] => accept(at),
        ['[', '*', ']', rest @ ..] => {
            if path.get(at) != Some(&'[') {
                return false;
            }
            let digits = path
                .get(at + 1..)
                .unwrap_or_default()
                .iter()
                .take_while(|c| c.is_ascii_digit())
                .count();
            digits > 0
                && path.get(at + 1 + digits) == Some(&']')
                && glob(rest, path, at + digits + 2, accept)
        }
        ['*', rest @ ..] => {
            let run = path
                .get(at..)
                .unwrap_or_default()
                .iter()
                .take_while(|c| **c != '.')
                .count();
            (0..=run).any(|length| glob(rest, path, at + length, accept))
        }
        [first, rest @ ..] => path.get(at) == Some(first) && glob(rest, path, at + 1, accept),
    }
}
