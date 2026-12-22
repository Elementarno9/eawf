//! Usage errors: a command line refused before any operation runs. Each
//! prints in the error format with code `usage_error` and exit 1, never
//! with clap's own text, and always names a next step: the replacement of
//! a 0.7.4 verb, the parser's suggestion, the valid values of a closed set
//! or the group's catalogue.

use std::io::Write as _;
use std::process::ExitCode;

use clap::error::{ContextKind, ContextValue, ErrorKind};
use eawf_model::error::{DomainError, ErrorCode, ExitCode as Exit, RefusalEnvelope, render_json};

use crate::catalogue::{self, Family};

/// A refused command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageError {
    /// The cause in one sentence.
    pub message: String,
    /// The offending word of the command line, if one is.
    pub entity_ref: Option<String>,
    /// The next step; never empty.
    pub remediation: String,
}

/// Why a command did not finish.
#[derive(Debug)]
pub enum Failure {
    /// The command line is refused.
    Usage(UsageError),
    /// A defect in eawf, such as an output that does not serialize.
    Defect(String),
    /// The verb printed its outcome; the process exits with this status.
    Exit(Exit),
}

impl From<UsageError> for Failure {
    fn from(error: UsageError) -> Self {
        Self::Usage(error)
    }
}

impl Failure {
    /// Prints the failure and returns the status to exit with, in the
    /// error format: as one JSON document on stdout when `json` is set and
    /// as `error`, `hint` and `exit_code` lines on stderr otherwise. A
    /// defect has no code in the closed error-code set, so its document
    /// carries the cause as the envelope's `message`.
    ///
    /// `operation` is the command path the envelope names.
    pub fn print(self, operation: &str, json: bool) -> ExitCode {
        match self {
            Self::Usage(error) => print_usage(error, operation, json),
            Self::Defect(message) => print_defect(&message, operation, json),
            Self::Exit(code) => ExitCode::from(code.code()),
        }
    }
}

fn print_usage(error: UsageError, operation: &str, json: bool) -> ExitCode {
    let exit = Exit::UserError;
    if json {
        let envelope = RefusalEnvelope {
            operation: operation.to_owned(),
            exit,
            errors: vec![DomainError {
                code: ErrorCode::UsageError,
                message: error.message,
                entity_ref: error.entity_ref,
                guard: None,
                remediation: error.remediation,
            }],
            message: None,
            correlation_id: None,
        };
        match render_json(&envelope) {
            Ok(text) => println!("{text}"),
            Err(defect) => return print_defect(&defect.to_string(), operation, false),
        }
    } else {
        // A closed stderr leaves nothing to report to.
        let _ = writeln!(
            std::io::stderr(),
            "error: {}\nhint: {}\nexit_code: {} ({})",
            error.message,
            error.remediation,
            exit.code(),
            exit.name()
        );
    }
    ExitCode::from(exit.code())
}

/// Prints a defect: as a refusal envelope with no `errors` and `message`
/// as its cause when `json` is set, else as text on stderr. An envelope
/// that does not render falls back to the text.
fn print_defect(message: &str, operation: &str, json: bool) -> ExitCode {
    let exit = Exit::InternalError;
    if json {
        let envelope = RefusalEnvelope {
            operation: operation.to_owned(),
            exit,
            errors: Vec::new(),
            message: Some(message.to_owned()),
            correlation_id: None,
        };
        if let Ok(text) = render_json(&envelope) {
            println!("{text}");
            return ExitCode::from(exit.code());
        }
    }
    let _ = writeln!(
        std::io::stderr(),
        "error: {message}\nexit_code: {} ({})",
        exit.code(),
        exit.name()
    );
    ExitCode::from(exit.code())
}

/// Returns the remediation of last resort: the catalogue of `group`, or
/// the whole catalogue when the command line names no group.
pub fn catalogue_hint(group: Option<&str>) -> String {
    group.map_or_else(
        || "run eawf verbs".to_owned(),
        |group| format!("run eawf verbs {group}"),
    )
}

/// Returns `valid values: <a>, <b>, ...` for a closed set.
pub fn valid_values<'a>(values: impl IntoIterator<Item = &'a str>) -> String {
    format!(
        "valid values: {}",
        values.into_iter().collect::<Vec<_>>().join(", ")
    )
}

/// Returns the path of a 0.7.4 verb that this binary does not serve and
/// its usage error, when the leading `words` of the command line name one
/// beyond the `known` words the command tree recognises; `None` otherwise.
/// The longest 0.7.4 path wins,
/// so a dropped three-word path is reported before the two-word verb it
/// starts with, and a dropped subcommand is reported before a group's
/// positional argument could take it as a value.
pub fn legacy_verb(words: &[String], known: usize) -> Option<(String, UsageError)> {
    let row = catalogue::rows()
        .filter(|row| row.family == Family::Legacy && !row.remediation.is_empty())
        .filter(|row| {
            let path: Vec<&str> = row.verb.split(' ').collect();
            path.len() > known
                && path.len() <= words.len()
                && path.iter().zip(words).all(|(part, word)| part == word)
        })
        .max_by_key(|row| row.verb.split(' ').count())?;
    let error = UsageError {
        message: format!("unknown command: {}", row.verb),
        entity_ref: words.get(known).cloned(),
        remediation: row.remediation.to_owned(),
    };
    Some((row.verb.to_owned(), error))
}

/// Translates a clap parse error into a usage error.
///
/// `path` holds the command words the tree recognised before the error,
/// and names the group whose catalogue is the hint of last resort.
pub fn from_clap(error: &clap::Error, path: &[String]) -> UsageError {
    let kind = error.kind();
    let group = path.first().map(String::as_str);
    let fallback = catalogue_hint(group);
    let shown = |words: &[String]| {
        if words.is_empty() {
            "eawf".to_owned()
        } else {
            format!("eawf {}", words.join(" "))
        }
    };
    if kind == ErrorKind::InvalidSubcommand {
        let word = string(error, ContextKind::InvalidSubcommand).unwrap_or_default();
        let remediation = strings(error, ContextKind::SuggestedSubcommand)
            .first()
            .map_or(fallback, |suggestion| {
                format!("did you mean {} {suggestion}", shown(path))
            });
        let mut words = path.to_vec();
        words.push(word.clone());
        return UsageError {
            message: format!("unknown command: {}", words.join(" ")),
            entity_ref: Some(word),
            remediation,
        };
    }
    if kind == ErrorKind::UnknownArgument {
        let word = string(error, ContextKind::InvalidArg).unwrap_or_default();
        let what = if word.starts_with('-') {
            "unknown flag"
        } else {
            "unexpected argument"
        };
        let remediation = string(error, ContextKind::SuggestedArg)
            .map_or(fallback, |suggestion| format!("did you mean {suggestion}"));
        return UsageError {
            message: format!("{what} for {}: {word}", shown(path)),
            entity_ref: Some(word),
            remediation,
        };
    }
    if kind == ErrorKind::InvalidValue {
        let value = string(error, ContextKind::InvalidValue).unwrap_or_default();
        let arg = string(error, ContextKind::InvalidArg).unwrap_or_default();
        let valid = strings(error, ContextKind::ValidValue);
        if value.is_empty() && valid.is_empty() {
            return UsageError {
                message: format!("{arg} needs a value"),
                entity_ref: Some(flag_word(&arg)),
                remediation: fallback,
            };
        }
        let remediation = if valid.is_empty() {
            fallback
        } else {
            valid_values(valid.iter().map(String::as_str))
        };
        return UsageError {
            message: format!("{value:?} is not a valid value for {arg}"),
            entity_ref: Some(value),
            remediation,
        };
    }
    if kind == ErrorKind::MissingRequiredArgument {
        let missing = strings(error, ContextKind::InvalidArg);
        return UsageError {
            message: format!(
                "{} misses a required argument: {}",
                shown(path),
                missing.join(", ")
            ),
            entity_ref: missing.first().map(|arg| flag_word(arg)),
            remediation: fallback,
        };
    }
    if kind == ErrorKind::MissingSubcommand
        || kind == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    {
        return UsageError {
            message: format!("{} needs a verb", shown(path)),
            entity_ref: path.last().cloned(),
            remediation: fallback,
        };
    }
    if kind == ErrorKind::ArgumentConflict {
        // A flag beside a subcommand of a verb such as `doctor` conflicts
        // with no named argument.
        let Some(arg) = string(error, ContextKind::InvalidArg) else {
            return UsageError {
                message: format!(
                    "{} takes its flags or one of its verbs, not both",
                    shown(path)
                ),
                entity_ref: path.last().cloned(),
                remediation: fallback,
            };
        };
        let prior = strings(error, ContextKind::PriorArg);
        return UsageError {
            message: format!("{arg} cannot be used with {}", prior.join(", ")),
            entity_ref: Some(flag_word(&arg)),
            remediation: fallback,
        };
    }
    let arg = string(error, ContextKind::InvalidArg);
    UsageError {
        message: format!(
            "{} refuses the command line: {}",
            shown(path),
            kind.as_str().unwrap_or("invalid arguments")
        ),
        entity_ref: arg.map(|arg| flag_word(&arg)),
        remediation: fallback,
    }
}

/// Returns the flag of a clap argument rendering such as `--actor <KEY>`.
fn flag_word(rendered: &str) -> String {
    rendered
        .split(' ')
        .next()
        .unwrap_or(rendered)
        .trim_matches(|c| c == '<' || c == '>')
        .to_owned()
}

fn string(error: &clap::Error, kind: ContextKind) -> Option<String> {
    if let Some(ContextValue::String(value)) = error.get(kind) {
        Some(value.clone())
    } else {
        strings(error, kind).into_iter().next()
    }
}

fn strings(error: &clap::Error, kind: ContextKind) -> Vec<String> {
    if let Some(ContextValue::Strings(values)) = error.get(kind) {
        values.clone()
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::legacy_verb;

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn legacy_verb_needs_more_words_than_the_tree_knows() {
        assert_eq!(legacy_verb(&[], 0), None);
        // memory list is a 0.7.4 path and a current verb: the tree wins.
        assert_eq!(legacy_verb(&words(&["memory", "list"]), 2), None);
        let (verb, error) = legacy_verb(&words(&["cc", "statusline", "prewarm"]), 2).unwrap();
        assert_eq!(verb, "cc statusline prewarm");
        assert_eq!(error.entity_ref.as_deref(), Some("prewarm"));
        let (verb, error) = legacy_verb(&words(&["daemon", "status", "--json"]), 0).unwrap();
        assert_eq!(verb, "daemon status");
        assert_eq!(error.remediation, "replaced by eawf hub status");
    }
}
