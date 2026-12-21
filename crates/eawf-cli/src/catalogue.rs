//! The verb catalogue of `eawf verbs` and the help text, both read from
//! the clap command tree, with the operation, mutating mark and payload
//! type of each verb taken from the compiled verb table.

use std::collections::HashMap;

use clap::{Arg, ArgAction, Command, ValueHint};
use serde::Serialize;

/// The verb table: the 270 verbs of 0.7.4 and the 149 of this release.
const VERBS_TSV: &str = include_str!("../data/verbs.tsv");

/// The flag a payload verb reads its request from.
const PAYLOAD_FLAG: &str = "--from-spec";

/// The release a verb table row belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    /// A verb of eawf 0.7.4, with its disposition.
    Legacy,
    /// A verb this binary serves.
    Current,
}

/// One row of the verb table, with the columns the binary reads.
#[derive(Debug, Clone, Copy)]
pub struct Row {
    /// The release the row belongs to.
    pub family: Family,
    /// The command path after `eawf`, words separated by one space.
    pub verb: &'static str,
    /// The hint a 0.7.4 verb this binary refuses prints; empty otherwise.
    pub remediation: &'static str,
    /// The hub operation of a current verb, or `local`.
    pub operation: &'static str,
    /// Whether a current verb changes state.
    pub mutating: bool,
    /// The request type a payload verb reads; empty otherwise.
    pub payload: &'static str,
}

/// Returns every row of the verb table, in table order.
pub fn rows() -> impl Iterator<Item = Row> {
    VERBS_TSV.lines().skip(1).filter_map(|line| {
        let fields: Vec<&'static str> = line.split('\t').collect();
        let [
            family,
            _id,
            verb,
            _group,
            _section,
            _disposition,
            _replacement,
            remediation,
            operation,
            _operations,
            mutating,
            _effect,
            payload,
            ..,
        ] = fields.as_slice()
        else {
            return None;
        };
        Some(Row {
            family: if *family == "legacy" {
                Family::Legacy
            } else {
                Family::Current
            },
            verb,
            remediation,
            operation,
            mutating: *mutating == "yes",
            payload,
        })
    })
}

/// One catalogue record: what an agent needs to call one verb.
#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    /// The command path after `eawf`.
    pub verb: String,
    /// The first word of the path.
    pub group: String,
    /// One sentence saying what the verb does.
    pub summary: String,
    /// The positional arguments, in order.
    pub args: Vec<ArgRecord>,
    /// The flags, global flags excluded.
    pub flags: Vec<FlagRecord>,
    /// The hub operation the verb sends, or `local`.
    pub operation: String,
    /// Whether the verb changes state.
    pub mutating: bool,
    /// The request a payload verb reads, or null.
    pub payload: Option<PayloadRecord>,
    /// One command line that parses, keys in their canonical forms.
    pub example: String,
    /// The usage line text mode prints; not a catalogue key.
    #[serde(skip)]
    pub usage: String,
}

/// One positional argument of a [`Record`].
#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ArgRecord {
    /// The placeholder name.
    pub name: String,
    /// Whether the verb needs it.
    pub required: bool,
}

/// One flag of a [`Record`].
#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FlagRecord {
    /// The flag as typed, such as `--to`.
    pub name: String,
    /// `bool` for a switch, `path` for a file or folder, else `string`.
    #[serde(rename = "type")]
    pub kind: &'static str,
    /// Whether the verb needs it.
    pub required: bool,
    /// The closed set of values, or null.
    pub values: Option<Vec<String>>,
    /// The value taken when the flag is absent, or null.
    pub default: Option<String>,
}

/// The request of a payload verb.
#[derive(Debug, Clone, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PayloadRecord {
    /// Always `--from-spec`.
    pub flag: &'static str,
    /// The request type name, as `eawf schema dump` takes it.
    #[serde(rename = "type")]
    pub kind: String,
}

/// Whether `command` is a verb: a leaf, or a node such as `doctor` whose
/// subcommands are optional. A group whose subcommand is required is not.
fn is_verb(command: &Command) -> bool {
    !command.has_subcommands() || !command.is_subcommand_required_set()
}

/// Returns `(path, command)` of every verb under `root`, in tree order.
fn verbs(root: &Command) -> Vec<(Vec<String>, &Command)> {
    let mut found = Vec::new();
    collect(root, &mut Vec::new(), &mut found);
    found
}

fn collect<'a>(
    command: &'a Command,
    path: &mut Vec<String>,
    found: &mut Vec<(Vec<String>, &'a Command)>,
) {
    if !path.is_empty() && is_verb(command) {
        found.push((path.clone(), command));
    }
    for sub in command.get_subcommands() {
        path.push(sub.get_name().to_owned());
        collect(sub, path, found);
        path.pop();
    }
}

/// Returns the catalogue record of every verb of `root` that the verb
/// table lists, in tree order.
pub fn records(root: &Command) -> Vec<Record> {
    let table: HashMap<&str, Row> = rows()
        .filter(|row| row.family == Family::Current)
        .map(|row| (row.verb, row))
        .collect();
    verbs(root)
        .into_iter()
        .filter_map(|(path, command)| {
            let row = table.get(path.join(" ").as_str())?;
            Some(record(&path, command, row))
        })
        .collect()
}

fn record(path: &[String], command: &Command, row: &Row) -> Record {
    let payload = (!row.payload.is_empty()).then(|| PayloadRecord {
        flag: PAYLOAD_FLAG,
        kind: row.payload.to_owned(),
    });
    Record {
        verb: path.join(" "),
        group: path.first().cloned().unwrap_or_default(),
        summary: summary(command),
        args: command
            .get_positionals()
            .map(|arg| ArgRecord {
                name: placeholder(arg),
                required: arg.is_required_set(),
            })
            .collect(),
        flags: flags(command)
            .map(|arg| FlagRecord {
                name: flag_name(arg),
                kind: value_kind(arg),
                required: arg.is_required_set(),
                values: closed_set(arg),
                default: arg
                    .get_default_values()
                    .first()
                    .map(|value| value.to_string_lossy().into_owned()),
            })
            .collect(),
        operation: row.operation.to_owned(),
        mutating: row.mutating,
        example: example(path, command, payload.is_some()),
        usage: usage_line(path, command),
        payload,
    }
}

fn summary(command: &Command) -> String {
    command
        .get_about()
        .map(ToString::to_string)
        .unwrap_or_default()
}

fn flags(command: &Command) -> impl Iterator<Item = &Arg> {
    command
        .get_arguments()
        .filter(|arg| !arg.is_positional() && !arg.is_global_set())
}

fn placeholder(arg: &Arg) -> String {
    arg.get_value_names()
        .and_then(|names| names.first())
        .map_or_else(|| arg.get_id().to_string(), ToString::to_string)
}

fn flag_name(arg: &Arg) -> String {
    arg.get_long().map_or_else(
        || {
            arg.get_short()
                .map_or_else(|| arg.get_id().to_string(), |short| format!("-{short}"))
        },
        |long| format!("--{long}"),
    )
}

fn value_kind(arg: &Arg) -> &'static str {
    let hint = arg.get_value_hint();
    if !arg.get_action().takes_values() {
        "bool"
    } else if hint == ValueHint::AnyPath
        || hint == ValueHint::FilePath
        || hint == ValueHint::DirPath
    {
        "path"
    } else {
        "string"
    }
}

fn closed_set(arg: &Arg) -> Option<Vec<String>> {
    let values: Vec<String> = arg
        .get_possible_values()
        .iter()
        .filter(|value| !value.is_hide_set())
        .map(|value| value.get_name().to_owned())
        .collect();
    (arg.get_action().takes_values() && !values.is_empty()).then_some(values)
}

fn repeats(arg: &Arg) -> bool {
    matches!(arg.get_action(), ArgAction::Append)
}

/// Returns the sample an example puts in place of a placeholder: a key in
/// its canonical form, or a plausible value.
fn sample(placeholder: &str) -> String {
    let sample = match placeholder {
        "TASK" => "ABC-0042",
        "CODE" => "ABC",
        "MLS" => "MLS-0012",
        "BAT" => "BAT-0411",
        "PRV" => "PRV-0007",
        "RUN" => "RUN-00000412",
        "QSET or ACT" => "QSET-0007",
        "ACT" => "ACT-0044",
        "DECISION" => "D104",
        "KEY" => "TRK-CORE",
        "STATUS" => "COMPLETED",
        "version" | "VERSION" => "0.1.0",
        "Type" => "SubmitPlanParams",
        "SPEC" => "payload.json",
        "FILE" => "export.tar",
        "LEAF" => "statusline.limit_scale",
        "VALUE" => "0.5",
        "RUNTIME" => "claude-code",
        "EVENT" => "session_start",
        "WORKSPACE" => "main",
        "id" => "eawf.core.vcs",
        "NOTE" => "note-0001",
        "path" => "../abc-0042",
        "name" => "scratch-1",
        other => return other.to_lowercase(),
    };
    sample.to_owned()
}

/// Returns the example of the verb at `path`: its required arguments and
/// flags with samples, and the payload flag of a payload verb.
fn example(path: &[String], command: &Command, payload: bool) -> String {
    let mut words = vec!["eawf".to_owned()];
    words.extend(path.iter().cloned());
    for arg in command
        .get_positionals()
        .filter(|arg| arg.is_required_set())
    {
        words.push(sample(&placeholder(arg)));
    }
    for arg in flags(command) {
        let name = flag_name(arg);
        if arg.is_required_set() || (payload && name == PAYLOAD_FLAG) {
            words.push(name);
            if arg.get_action().takes_values() {
                words.push(
                    closed_set(arg)
                        .and_then(|values| values.into_iter().next())
                        .unwrap_or_else(|| sample(&placeholder(arg))),
                );
            }
        }
    }
    words.join(" ")
}

/// Returns the usage line of the verb at `path`.
fn usage_line(path: &[String], command: &Command) -> String {
    let mut words = vec!["eawf".to_owned()];
    words.extend(path.iter().cloned());
    for arg in command.get_positionals() {
        let more = if repeats(arg) { "..." } else { "" };
        let name = format!("<{}>{more}", placeholder(arg));
        words.push(if arg.is_required_set() {
            name
        } else {
            format!("[{name}]")
        });
    }
    for arg in flags(command) {
        let flag = shown_flag(arg);
        words.push(if arg.is_required_set() {
            flag
        } else {
            format!("[{flag}]")
        });
    }
    words.join(" ")
}

/// Returns the help text of the node at `path`: for a verb, its usage
/// line, summary, arguments and flags with type, required mark and closed
/// set, its `example:` line and, for a payload verb, its `payload:` line;
/// for a group, one line per verb beneath it. Both end naming the
/// catalogue command.
pub fn help(root: &Command, path: &[String], command: &Command) -> String {
    let verb = path.join(" ");
    let record = records(root)
        .into_iter()
        .find(|record| record.verb == verb && is_verb(command));
    let mut out = match record {
        Some(record) => verb_help(path, command, &record),
        None => group_help(path, command),
    };
    out.push(String::new());
    out.push(
        "eawf verbs --json lists every verb with its arguments, flags and example.".to_owned(),
    );
    out.join("\n") + "\n"
}

fn verb_help(path: &[String], command: &Command, record: &Record) -> Vec<String> {
    let mut out = vec![format!("usage: {}", record.usage), record.summary.clone()];
    let positionals: Vec<&Arg> = command.get_positionals().collect();
    if !positionals.is_empty() {
        out.push(String::new());
        out.push("arguments:".to_owned());
        for arg in positionals {
            out.push(format!(
                "  <{}>  {}, {}{}",
                placeholder(arg),
                value_kind(arg),
                required_mark(arg.is_required_set()),
                arg_help(arg)
            ));
        }
    }
    let flag_args: Vec<&Arg> = flags(command).collect();
    if !flag_args.is_empty() {
        out.push(String::new());
        out.push("flags:".to_owned());
        for (arg, flag) in flag_args.into_iter().zip(&record.flags) {
            let values = flag
                .values
                .as_ref()
                .map(|values| format!(", values: {}", values.join(", ")))
                .unwrap_or_default();
            let default = flag
                .default
                .as_ref()
                .map(|default| format!(", default: {default}"))
                .unwrap_or_default();
            out.push(format!(
                "  {}  {}, {}{values}{default}{}",
                shown_flag(arg),
                flag.kind,
                required_mark(flag.required),
                arg_help(arg)
            ));
        }
    }
    out.push(String::new());
    out.push(format!("example: {}", record.example));
    if let Some(payload) = &record.payload {
        out.push(format!(
            "payload: {}; print one with --example, test a file with --check",
            payload.kind
        ));
    }
    if command.has_subcommands() {
        out.push(String::new());
        out.push(format!("verbs under eawf {}:", record.verb));
        out.extend(verb_lines(command, path));
    }
    out
}

fn group_help(path: &[String], command: &Command) -> Vec<String> {
    let mut out = Vec::new();
    if path.is_empty() {
        out.push("usage: eawf [global flags] <group> <verb> [<KEY>...] [flags]".to_owned());
        out.push(summary(command));
        out.push(String::new());
        out.push("global flags:".to_owned());
        for arg in command.get_arguments().filter(|arg| arg.is_global_set()) {
            let shown = arg.get_short().map_or_else(
                || shown_flag(arg),
                |short| format!("-{short}, {}", shown_flag(arg)),
            );
            out.push(format!("  {shown}  {}", help_text(arg)));
        }
    } else {
        out.push(format!("usage: eawf {} <verb>", path.join(" ")));
        out.push(summary(command));
    }
    out.push(String::new());
    out.push("verbs:".to_owned());
    out.extend(verb_lines(command, path));
    out
}

/// Returns a flag as usage and help show it: with its placeholder when it
/// takes a value.
fn shown_flag(arg: &Arg) -> String {
    let name = flag_name(arg);
    if arg.get_action().takes_values() {
        format!("{name} <{}>", placeholder(arg))
    } else {
        name
    }
}

const fn required_mark(required: bool) -> &'static str {
    if required { "required" } else { "optional" }
}

fn verb_lines(command: &Command, path: &[String]) -> Vec<String> {
    verbs(command)
        .into_iter()
        .map(|(below, verb)| {
            let full: Vec<String> = path.iter().chain(&below).cloned().collect();
            format!("  {}  {}", full.join(" "), summary(verb))
        })
        .collect()
}

fn help_text(arg: &Arg) -> String {
    arg.get_help().map(ToString::to_string).unwrap_or_default()
}

fn arg_help(arg: &Arg) -> String {
    let text = help_text(arg);
    if text.is_empty() {
        text
    } else {
        format!(": {text}")
    }
}

#[cfg(test)]
mod tests {
    use super::records;
    use crate::cli::tree;

    #[test]
    fn verb_catalogue_examples_parse_against_the_clap_tree() {
        let root = tree();
        let records = records(&root);
        assert_eq!(records.len(), 149);
        for record in records {
            let parsed = root.clone().try_get_matches_from(record.example.split(' '));
            assert!(
                parsed.is_ok(),
                "{}: {:?}",
                record.example,
                parsed.err().map(|error| error.kind())
            );
        }
    }
}
