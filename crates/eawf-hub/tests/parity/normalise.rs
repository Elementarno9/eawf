//! The normaliser of spec 10 item 2: rules N0 to N11 rewrite a copy of a
//! record so that values describing the recording rather than the
//! behaviour compare equal.
//!
//! N8 ([`untemplate`]) applies to the whole record first, before the
//! mapping; [`normalise`] then applies the others. For a value the first
//! matching rule wins, in the order N10, N3, N9, N2, N1, N5, N4, N6; a
//! string longer than 20 characters then has the inline shapes of N1, N2
//! and N4 replaced wherever they occur, and N11 applies last.

use serde_json::{Map, Value};

use crate::shapes::{self, TIME_VALUE, VALUE_SHAPES};

/// N0: the fields that describe the recording, never compared.
const ENVELOPE: [&str; 8] = [
    "recorded_at",
    "context",
    "fixture.tree_sha256",
    "rpc.request.id",
    "rpc.response.id",
    "cli.stderr",
    "eawf",
    "template",
];

/// N6: the context folders replaced inside every string, with their
/// tokens.
const CONTEXT: [(&str, &str); 4] = [
    ("root", "<root>"),
    ("runtime", "<runtime>"),
    ("home", "<home>"),
    ("base", "<base>"),
];

/// N7: the arrays whose order 0.7.4 does not fix, compared as multisets.
const UNORDERED: [&str; 3] = [
    "cli.stdout.warnings",
    "cli.stdout.errors",
    "rpc.response.result.in_flight",
];

/// N9: the counters that advance with every commit.
const SEQUENCE_KEYS: [&str; 8] = [
    "canonical_sequence",
    "source_cursor",
    "projection_revision",
    "client_cursor",
    "server_cursor",
    "last_sequence",
    "backlog_count",
    "cursor",
];

/// N10: the doctor checks that read machine-wide state.
const MACHINE_CHECKS: [&str; 1] = ["leftovers"];

/// N10: the paths whose values are read from the daemon's log.
const VOLATILE: [&str; 2] = ["cli.stdout.result.lines", "cli.stdout.result.lines[*]"];

/// Strings and object keys longer than this get the inline shapes.
const INLINE_ABOVE: usize = 20;

/// N8: puts the record's stored template in place of the request values
/// filled from it, so values drawn from the tree compare as their
/// placeholders.
///
/// # Returns
///
/// A copy of `record` whose `cli.argv` and `cli.stdin`, or
/// `rpc.request.params` (the whole `rpc.request` for a `raw` frame), are
/// the template's; the record itself when it has no template.
pub fn untemplate(record: &Value) -> Value {
    let mut out = record.clone();
    let Some(template) = record.get("template").and_then(Value::as_object) else {
        return out;
    };
    let surface = record.get("surface").and_then(Value::as_str);
    if surface == Some("cli") && template.contains_key("argv") {
        if let Some(cli) = out.get_mut("cli").and_then(Value::as_object_mut) {
            for field in ["argv", "stdin"] {
                if let Some(value) = template.get(field) {
                    cli.insert(field.to_owned(), value.clone());
                }
            }
        }
    } else if surface == Some("rpc")
        && let Some(rpc) = out.get_mut("rpc").and_then(Value::as_object_mut)
    {
        if let Some(raw) = template.get("raw") {
            rpc.insert("request".to_owned(), raw.clone());
        } else if let Some(params) = template.get("params")
            && let Some(request) = rpc.get_mut("request").and_then(Value::as_object_mut)
        {
            request.insert("params".to_owned(), params.clone());
        }
    }
    out
}

/// Applies rules N0 to N7 and N9 to N11 to a copy of `record`, after N8
/// and the mapping.
///
/// # Returns
///
/// The normalised copy.
pub fn normalise(record: &Value) -> Value {
    let mut out = record.clone();
    let mut prefixes: Vec<(String, &str)> = CONTEXT
        .iter()
        .filter_map(|(key, token)| {
            record
                .pointer(&format!("/context/{key}"))
                .and_then(Value::as_str)
                .filter(|folder| !folder.is_empty())
                .map(|folder| (folder.to_owned(), *token))
        })
        .collect();
    // Longest first, so a folder inside another is replaced before it.
    prefixes.sort_by_key(|(folder, _)| std::cmp::Reverse(folder.chars().count()));
    for path in ENVELOPE {
        remove(&mut out, path);
    }
    let creates = out
        .get("operation")
        .and_then(Value::as_str)
        .is_some_and(|operation| operation.ends_with("create"));
    if creates {
        sequence_anchor(&mut out);
    }
    Normaliser { prefixes }.value(out, "", "")
}

/// N9: a create's `expected_revision` is the tree's canonical sequence, in
/// the request params or after `--expected-revision`.
fn sequence_anchor(record: &mut Value) {
    if let Some(revision) = record.pointer_mut("/rpc/request/params/expected_revision")
        && (revision.is_i64() || revision.is_u64())
    {
        *revision = Value::from("<sequence>");
    }
    if let Some(argv) = record
        .pointer_mut("/cli/argv")
        .and_then(Value::as_array_mut)
        && let Some(flag) = argv.iter().position(|word| word == "--expected-revision")
        && let Some(value) = argv.get_mut(flag + 1)
    {
        *value = Value::from("<sequence>");
    }
}

/// Removes the field at the dotted `path`, if every object on the way
/// exists.
pub fn remove(record: &mut Value, path: &str) {
    let (parent, last) = path.rsplit_once('.').unwrap_or(("", path));
    let mut node = record;
    if !parent.is_empty() {
        for part in parent.split('.') {
            match node.get_mut(part) {
                Some(child) => node = child,
                None => return,
            }
        }
    }
    if let Some(object) = node.as_object_mut() {
        object.remove(last);
    }
}

struct Normaliser<'a> {
    /// The record's context folders with their N6 tokens, longest first.
    prefixes: Vec<(String, &'a str)>,
}

impl Normaliser<'_> {
    fn value(&self, value: Value, key: &str, path: &str) -> Value {
        match value {
            Value::Object(object) => {
                let object = machine_check(object);
                Value::Object(
                    object
                        .into_iter()
                        .map(|(child, value)| {
                            let at = if path.is_empty() {
                                child.clone()
                            } else {
                                format!("{path}.{child}")
                            };
                            let value = self.value(value, &child, &at);
                            (object_key(child), value)
                        })
                        .collect(),
                )
            }
            Value::Array(items) => {
                let at = format!("{path}[*]");
                let mut items: Vec<Value> = items
                    .into_iter()
                    .map(|item| self.value(item, key, &at))
                    .collect();
                if UNORDERED.contains(&path) {
                    items.sort_by_cached_key(Value::to_string);
                }
                Value::Array(items)
            }
            scalar @ (Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => {
                self.scalar(scalar, key, path)
            }
        }
    }

    fn scalar(&self, value: Value, key: &str, path: &str) -> Value {
        if VOLATILE.contains(&path) {
            return Value::from("<volatile>");
        }
        let integer = value.is_i64() || value.is_u64();
        if integer && (key == "pid" || key.ends_with("_pid")) {
            return Value::from("<pid>");
        }
        if SEQUENCE_KEYS.contains(&key) && is_counter(&value) {
            return Value::from("<sequence>");
        }
        if value.is_number() && is_duration_key(key) {
            return Value::from("<duration>");
        }
        let Value::String(text) = value else {
            return value;
        };
        if shapes::is_match(TIME_VALUE, &text) || (is_time_key(key) && !text.is_empty()) {
            return Value::from("<time>");
        }
        if let Some((_, token)) = VALUE_SHAPES
            .iter()
            .find(|(pattern, _)| shapes::is_match(pattern, &text))
        {
            return Value::from(*token);
        }
        let mut text = text;
        for (folder, token) in &self.prefixes {
            text = text.replace(folder.as_str(), token);
        }
        if text.chars().count() > INLINE_ABOVE {
            text = shapes::inline(&text);
            if text.contains('\n') {
                text = trim_line_ends(&text);
            }
        }
        Value::String(text)
    }
}

/// N10: the `detail` and `status` of a machine-wide doctor check.
fn machine_check(mut object: Map<String, Value>) -> Map<String, Value> {
    let named = object
        .get("name")
        .and_then(Value::as_str)
        .is_some_and(|name| MACHINE_CHECKS.contains(&name));
    if named && object.contains_key("detail") {
        object.insert("detail".to_owned(), Value::from("<machine>"));
        object.insert("status".to_owned(), Value::from("<machine>"));
    }
    object
}

/// N4: an object key longer than 20 characters gets the inline shapes, as
/// a map keyed by generated ids does.
fn object_key(key: String) -> String {
    if key.chars().count() > INLINE_ABOVE {
        shapes::inline(&key)
    } else {
        key
    }
}

/// N9: a non-negative integer, or a string of digits.
fn is_counter(value: &Value) -> bool {
    match value {
        Value::Number(number) => number.is_u64(),
        Value::String(text) => !text.is_empty() && text.chars().all(|c| c.is_ascii_digit()),
        Value::Null | Value::Bool(_) | Value::Array(_) | Value::Object(_) => false,
    }
}

/// N2: a key starting with `uptime`, `elapsed` or `duration`, or ending in
/// `_seconds` or `_ms`.
fn is_duration_key(key: &str) -> bool {
    ["uptime", "elapsed", "duration"]
        .iter()
        .any(|start| key.starts_with(start))
        || key.ends_with("_seconds")
        || key.ends_with("_ms")
}

/// N1: a key `at`, `timestamp`, `since` or `until`, alone or after `_`.
fn is_time_key(key: &str) -> bool {
    ["at", "timestamp", "since", "until"].iter().any(|word| {
        key.strip_suffix(word)
            .is_some_and(|head| head.is_empty() || head.ends_with('_'))
    })
}

/// N11: drops the spaces and tabs before each line end.
fn trim_line_ends(text: &str) -> String {
    text.split('\n')
        .map(|line| line.trim_end_matches([' ', '\t']))
        .collect::<Vec<_>>()
        .join("\n")
}
