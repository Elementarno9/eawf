//! `eawf statusline`: install, check and explain the status line.

use std::fs::{self, OpenOptions};
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand, ValueEnum};
use eawf_layout::User;
use eawf_model::error::ExitCode as Exit;
use serde_json::{Value, json};

use super::{DEV6, Invocation, not_built};
use crate::cli::{print_envelope, print_text};
use crate::hub_call;
use crate::usage::{Failure, UsageError};

/// The settings key Claude Code reads the status line command from.
const KEY: &str = "statusLine";

/// The value eawf writes under [`KEY`], as the operator sees it.
const LINE: &str = r#"{"type": "command", "command": "eawf cc statusline", "refreshInterval": 30}"#;

/// The verbs of `eawf statusline`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Install the status line in the Claude Code user settings.
    Install(Install),
    /// Check the status line installation.
    Doctor,
    /// Explain the segments of the status line.
    Legend,
}

/// Arguments of `eawf statusline install`.
#[derive(Debug, Args)]
pub struct Install {
    /// The settings file to write: the user's, or the repository's local
    /// file.
    #[arg(long, value_enum, default_value_t = Scope::User)]
    pub scope: Scope,
    /// Print the settings line and write nothing.
    #[arg(long)]
    pub print: bool,
    /// Replace a status line that runs another command.
    #[arg(long)]
    pub yes: bool,
}

/// The Claude Code settings file `eawf statusline install` writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Scope {
    /// `~/.claude/settings.json`.
    User,
    /// `.claude/settings.local.json` of the repository's main checkout.
    Local,
}

/// Runs `eawf statusline` and its verbs.
///
/// # Errors
///
/// Returns the usage error of a verb whose handler this build does not
/// hold, and the failures of [`install`].
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Install(args) => install(&args, invocation),
        Command::Doctor | Command::Legend => Err(not_built(invocation, DEV6).into()),
    }
}

/// What an install did.
#[derive(Debug, Clone, Copy)]
enum Outcome {
    Printed,
    Unchanged,
    Written,
}

impl Outcome {
    const fn name(self) -> &'static str {
        match self {
            Self::Printed => "printed",
            Self::Unchanged => "unchanged",
            Self::Written => "written",
        }
    }
}

/// Sets only the `statusLine` key of the settings file of `args.scope`,
/// keeping the rest of the file as it is written.
///
/// # Errors
///
/// Returns a usage error when the file holds another status line and
/// `--yes` is not given, when it is not a JSON object, or when the scope's
/// folder cannot be found; exit `NEEDS_OPERATOR` after printing the
/// refusal when the file cannot be written.
fn install(args: &Install, invocation: &Invocation) -> Result<(), Failure> {
    let path = settings_path(args.scope, invocation)?;
    let outcome = if args.print {
        if !invocation.json {
            print_text(&format!("\"{KEY}\": {LINE}\n"));
        }
        Outcome::Printed
    } else {
        write_line(&path, args.yes, invocation)?
    };
    if invocation.json {
        let line: Value =
            serde_json::from_str(LINE).map_err(|error| Failure::Defect(error.to_string()))?;
        return print_envelope(
            &invocation.verb,
            json!({ "path": path, "outcome": outcome.name(), "line": line }),
        );
    }
    match outcome {
        Outcome::Printed => {}
        Outcome::Unchanged => print_text(&format!(
            "statusline already installed in {}\n",
            path.display()
        )),
        Outcome::Written => print_text(&format!("statusline installed in {}\n", path.display())),
    }
    Ok(())
}

/// The settings file of `scope`.
///
/// # Errors
///
/// Returns a usage error when the home folder is unknown, or, for the
/// local scope, when no repository is found from `EAWF_ROOT`, `-w` or the
/// working directory; a defect when the working directory cannot be read.
fn settings_path(scope: Scope, invocation: &Invocation) -> Result<PathBuf, Failure> {
    let folder = match scope {
        Scope::User => User::host()
            .map(|user| user.home)
            .map_err(|error| UsageError {
                message: format!("cannot find the user settings: {error}"),
                entity_ref: None,
                remediation: "set HOME, or pass --scope local inside a repository".to_owned(),
            })?,
        Scope::Local => {
            let home = hub_call::repo_home(invocation)?;
            hub_call::discover(invocation)
                .map(|repo| repo.main_root)
                .map_err(|error| UsageError {
                    message: format!("no repository here: {error}"),
                    entity_ref: Some(home.display().to_string()),
                    remediation: "run it inside a repository, or pass --scope user".to_owned(),
                })?
        }
    };
    let file = match scope {
        Scope::User => "settings.json",
        Scope::Local => "settings.local.json",
    };
    Ok(folder.join(".claude").join(file))
}

/// Puts [`LINE`] under [`KEY`] in the file at `path`, replacing another
/// value only when `replace`.
///
/// # Errors
///
/// As [`install`].
fn write_line(path: &Path, replace: bool, invocation: &Invocation) -> Result<Outcome, Failure> {
    let line: Value =
        serde_json::from_str(LINE).map_err(|error| Failure::Defect(error.to_string()))?;
    let text = match fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(not_written(path, &error, invocation)),
    };
    let new_text = match text.as_deref().filter(|text| !text.trim().is_empty()) {
        None => format!("{{\n  \"{KEY}\": {LINE}\n}}\n"),
        Some(text) => {
            let Ok(Value::Object(settings)) = serde_json::from_str::<Value>(text) else {
                return Err(UsageError {
                    message: format!("{} is not a JSON object", path.display()),
                    entity_ref: Some(path.display().to_string()),
                    remediation: format!("fix the file, or add \"{KEY}\": {LINE} to it yourself"),
                }
                .into());
            };
            match settings.get(KEY) {
                Some(current) if *current == line => return Ok(Outcome::Unchanged),
                Some(current) if !replace => {
                    if !invocation.json {
                        print_text(&format!("\"{KEY}\": {current}\n"));
                    }
                    return Err(UsageError {
                        message: format!("{} holds another status line: {current}", path.display()),
                        entity_ref: Some(path.display().to_string()),
                        remediation: "run eawf statusline install --yes to replace it".to_owned(),
                    }
                    .into());
                }
                _ => with_line(text),
            }
        }
    };
    replace_file(path, &new_text).map_err(|error| not_written(path, &error, invocation))?;
    Ok(Outcome::Written)
}

/// `text`, a JSON object, with [`LINE`] as the value of [`KEY`]: in place
/// of the current value, else after the last member.
fn with_line(text: &str) -> String {
    let members = Members::of(text);
    if let Some(value) = members.value_of(KEY) {
        return format!("{}{LINE}{}", &text[..value.start], &text[value.end..]);
    }
    let (at, lead) = members
        .last_end
        .map_or((members.close, ""), |end| (end, ","));
    format!(
        "{}{lead}\n  \"{KEY}\": {LINE}\n{}",
        text[..at].trim_end(),
        text[at..].trim_start()
    )
}

/// Writes `text` over the file at `path` through a temporary file in the
/// same folder and a rename, keeping the file's permissions.
///
/// # Errors
///
/// Returns the operating system error of a file that cannot be opened for
/// writing, or of a temporary file that cannot be written or renamed.
fn replace_file(path: &Path, text: &str) -> io::Result<()> {
    let permissions = match fs::metadata(path) {
        Ok(metadata) => {
            // The rename would replace a read-only file, so ask first.
            OpenOptions::new().append(true).open(path)?;
            Some(metadata.permissions())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    if let Some(folder) = path.parent() {
        fs::create_dir_all(folder)?;
    }
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let written = fs::write(&temporary, text)
        .and_then(|()| permissions.map_or(Ok(()), |mode| fs::set_permissions(&temporary, mode)))
        .and_then(|()| fs::rename(&temporary, path));
    if written.is_err() {
        // Best effort: the write's own error is the one to report.
        let _ = fs::remove_file(&temporary);
    }
    written
}

/// Prints the refusal of a settings file that cannot be written, after
/// the settings line on stdout in text mode, and returns the
/// `NEEDS_OPERATOR` exit.
fn not_written(path: &Path, error: &io::Error, invocation: &Invocation) -> Failure {
    if !invocation.json {
        print_text(&format!("\"{KEY}\": {LINE}\n"));
    }
    hub_call::refuse_exit(
        invocation,
        Exit::NeedsOperator,
        &format!(
            "statusline not installed: {}: {error}; add the line above to that file",
            path.display()
        ),
    )
}

/// The top-level members of a JSON object text: the byte range of each
/// value, the end of the last value and the closing brace.
#[derive(Debug, Default)]
struct Members {
    values: Vec<(String, Range<usize>)>,
    last_end: Option<usize>,
    close: usize,
}

impl Members {
    /// Scans `text`, which parses as a JSON object.
    fn of(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut members = Self::default();
        let mut at = skip_space(bytes, 0) + 1;
        loop {
            at = skip_space(bytes, at);
            match bytes.get(at) {
                Some(b'"') => {}
                Some(b',') => {
                    at += 1;
                    continue;
                }
                _ => break,
            }
            let key_end = skip_string(bytes, at);
            let key = serde_json::from_str(&text[at..key_end]).unwrap_or_default();
            let start = skip_space(bytes, skip_space(bytes, key_end) + 1);
            let end = skip_value(bytes, start);
            members.values.push((key, start..end));
            members.last_end = Some(end);
            at = end;
        }
        members.close = at;
        members
    }

    fn value_of(&self, key: &str) -> Option<Range<usize>> {
        self.values
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, range)| range.clone())
    }
}

fn skip_space(bytes: &[u8], mut at: usize) -> usize {
    while bytes.get(at).is_some_and(u8::is_ascii_whitespace) {
        at += 1;
    }
    at
}

/// The end of the string that opens at `at`, after its closing quote.
fn skip_string(bytes: &[u8], mut at: usize) -> usize {
    at += 1;
    while let Some(byte) = bytes.get(at) {
        at += match byte {
            b'\\' => 2,
            b'"' => return at + 1,
            _ => 1,
        };
    }
    at
}

/// The end of the value that starts at `at`.
fn skip_value(bytes: &[u8], mut at: usize) -> usize {
    match bytes.get(at) {
        Some(b'"') => skip_string(bytes, at),
        Some(b'{' | b'[') => {
            let mut depth = 0usize;
            while let Some(byte) = bytes.get(at) {
                match byte {
                    b'"' => {
                        at = skip_string(bytes, at);
                        continue;
                    }
                    b'{' | b'[' => depth += 1,
                    b'}' | b']' => {
                        depth -= 1;
                        if depth == 0 {
                            return at + 1;
                        }
                    }
                    _ => {}
                }
                at += 1;
            }
            at
        }
        _ => {
            while bytes.get(at).is_some_and(|byte| {
                !matches!(byte, b',' | b'}' | b']') && !byte.is_ascii_whitespace()
            }) {
                at += 1;
            }
            at
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::Value;

    use super::{KEY, LINE, with_line};

    fn value(text: &str) -> Value {
        serde_json::from_str(text).unwrap_or_default()
    }

    #[test]
    fn with_line_replaces_only_the_status_line_and_keeps_the_rest() {
        let text = "{\n  \"b\": [1, {\"statusLine\": 2}],\n  \"statusLine\": {\"command\": \"x \\\" }\"},\n  \"a\": \"}\"\n}\n";
        let written = with_line(text);
        assert_eq!(
            written,
            format!(
                "{{\n  \"b\": [1, {{\"statusLine\": 2}}],\n  \"statusLine\": {LINE},\n  \"a\": \"}}\"\n}}\n"
            )
        );
        assert_eq!(value(&written)[KEY], value(LINE));
    }

    #[test]
    fn with_line_appends_after_the_last_member_or_into_an_empty_object() {
        let appended = with_line("{\"model\": \"opus\", \"n\": 1}\n");
        assert_eq!(
            appended,
            format!("{{\"model\": \"opus\", \"n\": 1,\n  \"{KEY}\": {LINE}\n}}\n")
        );
        assert_eq!(value(&appended)["n"], 1);
        let empty = with_line("{ }");
        assert_eq!(empty, format!("{{\n  \"{KEY}\": {LINE}\n}}"));
        assert_eq!(value(&empty)[KEY], value(LINE));
    }
}
