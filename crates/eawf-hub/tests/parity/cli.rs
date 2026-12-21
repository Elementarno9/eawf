//! The command-line side of a replay: the built `eawf` and its verb
//! catalogue, and one CLI exchange run with `EAWF_ROOT` at the shadow
//! import of its pre-exchange tree against the hub serving that import.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;

use serde_json::{Map, Value};

use super::hub::Reach;

/// The prefixes of the inherited variables the recording dropped before
/// every command (spec 10, "Recording rules").
const INHERITED_DROP: [&str; 6] = ["CLAUDE", "CODEX", "ANTHROPIC", "OPENAI", "EAWF_", "EA_"];

/// The fixed environment every recorded command ran under: one agent
/// session of Claude Code and the settings that fix rendering.
const RECORDED_ENV: [(&str, &str); 6] = [
    ("CLAUDECODE", "1"),
    ("CLAUDE_CODE_ENTRYPOINT", "cli"),
    (
        "CLAUDE_CODE_SESSION_ID",
        "5070a7e0-0000-4000-8000-000000000007",
    ),
    ("NO_COLOR", "1"),
    ("COLUMNS", "200"),
    ("TZ", "UTC"),
];

/// The context folders a CLI template names, filled from the replay's
/// context.
const PLACEHOLDERS: [&str; 4] = ["root", "runtime", "home", "base"];

/// What the built `eawf` does with one verb.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verb {
    /// The catalogue names no such verb.
    Missing,
    /// The verb changes state, which a shadow refuses.
    Mutating,
    /// The verb parses, but this build holds no handler for it.
    NotBuilt,
    /// A read the replay runs.
    Read,
}

/// The built `eawf` and its verb catalogue.
#[derive(Debug)]
pub struct Eawf {
    path: PathBuf,
    /// Each verb's command path with whether it mutates and the example
    /// command line the catalogue gives.
    verbs: BTreeMap<String, (bool, String)>,
}

impl Eawf {
    /// The `eawf` of this workspace, with `eawf-hook` beside it, built once
    /// per process with the Cargo that runs this one, and its catalogue as
    /// `eawf --json verbs` prints it.
    ///
    /// # Errors
    ///
    /// Returns why there is none: Cargo cannot be started, the build fails
    /// or reports no `eawf`, or the catalogue cannot be read; a failure is
    /// not retried in the same process.
    pub fn built() -> Result<&'static Self, String> {
        static BUILT: OnceLock<Result<Eawf, String>> = OnceLock::new();
        BUILT.get_or_init(build).as_ref().map_err(Clone::clone)
    }

    /// Classes the verb `command` starts with: the longest run of its
    /// leading words that is a catalogue verb, since a mapped command such
    /// as `lint path-leak-lint` carries its arguments. A read is probed once
    /// with its catalogue example followed by the rest of `command`, in an
    /// empty folder with no hub: the probe reaches the verb's handler, which
    /// answers the usage refusal of a verb, flag or argument this build does
    /// not hold, such as `run show --transcript`, or fails for want of a
    /// repository or a hub.
    ///
    /// # Errors
    ///
    /// Returns the error of a probe that cannot be run.
    pub fn verb(&self, command: &str) -> io::Result<Verb> {
        let words: Vec<&str> = command.split_whitespace().collect();
        let found = (1..=words.len()).rev().find_map(|count| {
            self.verbs
                .get(&words[..count].join(" "))
                .map(|verb| (verb, &words[count..]))
        });
        let Some(((mutating, example), rest)) = found else {
            return Ok(Verb::Missing);
        };
        if *mutating {
            return Ok(Verb::Mutating);
        }
        let empty = tempfile::tempdir()?;
        let output = self
            .command(empty.path(), empty.path())
            .arg("--json")
            .args(example.split_whitespace().skip(1))
            .args(rest)
            .env("EAWF_HOME", empty.path())
            .stdin(Stdio::null())
            .output()?;
        let refusal = serde_json::from_slice::<Value>(&output.stdout).unwrap_or(Value::Null);
        Ok(if is_not_built(&refusal) {
            Verb::NotBuilt
        } else {
            Verb::Read
        })
    }

    /// Runs the CLI exchange `cli`, the `cli` object of the mapped record:
    /// its argv and standard input with the context placeholders filled
    /// from `context`, in `shadow` with `EAWF_ROOT` there and `HOME` at
    /// the hub home `hub_home`, against the hub `reach` names.
    ///
    /// # Returns
    ///
    /// The finished process.
    ///
    /// # Errors
    ///
    /// Returns the error of a process that cannot be started or waited
    /// for, or whose standard input cannot be written.
    pub fn run(
        &self,
        cli: &Value,
        context: &Value,
        shadow: &Path,
        hub_home: &Path,
        reach: &Reach,
    ) -> io::Result<Output> {
        let words: Vec<String> = cli["argv"]
            .as_array()
            .into_iter()
            .flatten()
            .skip(1)
            .map(|word| fill(word.as_str().unwrap_or_default(), context))
            .collect();
        let mut command = self.command(shadow, hub_home);
        command.args(words);
        reach_env(&mut command, hub_home, reach);
        let stdin = cli["stdin"].as_str().map(|text| fill(text, context));
        command.stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        command.stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = command.spawn()?;
        if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(text.as_bytes())?;
        }
        child.wait_with_output()
    }

    /// The command that runs this `eawf` in `cwd` with `EAWF_ROOT` there,
    /// `HOME` at `home` and the recorded environment.
    fn command(&self, cwd: &Path, home: &Path) -> Command {
        let mut command = eawf_layout::process::command(&self.path);
        for (name, _) in std::env::vars_os() {
            if name
                .to_str()
                .is_some_and(|name| INHERITED_DROP.iter().any(|drop| name.starts_with(drop)))
            {
                command.env_remove(name);
            }
        }
        command
            .envs(RECORDED_ENV)
            .env("HOME", home)
            .env("EAWF_ROOT", cwd)
            .current_dir(cwd);
        command
    }
}

/// Sets the variables that make the client reach the hub: the hub home on
/// a socket, whose endpoint lies in it.
#[cfg(unix)]
fn reach_env(command: &mut Command, hub_home: &Path, _reach: &Reach) {
    command
        .env("EAWF_HOME", hub_home)
        .env("EAWF_INSTANCE", super::hub::INSTANCE);
}

/// Sets the variables that make the client reach the hub: the throwaway
/// instance the pipe is named after.
#[cfg(windows)]
fn reach_env(command: &mut Command, _hub_home: &Path, reach: &Reach) {
    let Reach::Pipe { instance, .. } = reach;
    command.env("EAWF_INSTANCE", instance.as_str());
}

/// The replayed `cli` object of a CLI exchange: the expected `cli`'s argv
/// and standard input as the comparison sees them, and the exit status,
/// standard output and standard error of `output`, parsed as the recorder
/// did: the document when stdout is JSON, the text otherwise.
pub fn outcome(expected: &Value, output: &Output) -> Value {
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let (stdout, raw) = match serde_json::from_str::<Value>(&text) {
        Ok(document) if !document.is_null() => (document, Value::Null),
        _ => (Value::Null, Value::from(text)),
    };
    let mut cli = Map::new();
    cli.insert("argv".to_owned(), expected["argv"].clone());
    cli.insert(
        "exit".to_owned(),
        output.status.code().map_or(Value::Null, Value::from),
    );
    cli.insert("stdout".to_owned(), stdout);
    cli.insert("stdout_raw".to_owned(), raw);
    cli.insert(
        "stderr".to_owned(),
        Value::from(String::from_utf8_lossy(&output.stderr).into_owned()),
    );
    if let Some(stdin) = expected.get("stdin") {
        cli.insert("stdin".to_owned(), stdin.clone());
    }
    Value::Object(cli)
}

/// `text` with each context placeholder `{root}`, `{runtime}`, `{home}`
/// and `{base}` replaced by that folder of `context`; any other
/// placeholder is left as written.
pub fn fill(text: &str, context: &Value) -> String {
    PLACEHOLDERS.iter().fold(text.to_owned(), |text, name| {
        match context.get(*name).and_then(Value::as_str) {
            Some(folder) => text.replace(&format!("{{{name}}}"), folder),
            None => text,
        }
    })
}

/// Whether `document` is the refusal `eawf` prints for a verb, flag or
/// argument this build holds no handler for: a `usage_error` whose next
/// step says it is not built in this release.
fn is_not_built(document: &Value) -> bool {
    let first = &document["errors"][0];
    first["code"] == "usage_error"
        && first["remediation"]
            .as_str()
            .is_some_and(|next| next.starts_with("not built in "))
}

/// Builds `eawf` and `eawf-hook` and reads the catalogue of the `eawf`
/// Cargo reports.
fn build() -> Result<Eawf, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let output = eawf_layout::process::command(&cargo)
        .args([
            "build",
            "--locked",
            "-p",
            "eawf-cli",
            "-p",
            "eawf-hook",
            "--bin",
            "eawf",
            "--bin",
            "eawf-hook",
            "--message-format=json",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("cannot start {}: {error}", cargo.to_string_lossy()))?;
    if !output.status.success() {
        return Err(format!("building eawf exited with {}", output.status));
    }
    let path = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| {
            message["reason"] == "compiler-artifact" && message["target"]["name"] == "eawf"
        })
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
        .ok_or_else(|| "cargo built no eawf executable".to_owned())?;
    let verbs = catalogue(&path).map_err(|error| format!("read the verb catalogue: {error}"))?;
    Ok(Eawf { path, verbs })
}

/// The catalogue `eawf --json verbs` prints: each verb with whether it
/// mutates and its example command line.
fn catalogue(eawf: &Path) -> io::Result<BTreeMap<String, (bool, String)>> {
    let output = eawf_layout::process::command(eawf)
        .args(["--json", "verbs"])
        .stdin(Stdio::null())
        .output()?;
    let document: Value = serde_json::from_slice(&output.stdout).map_err(io::Error::other)?;
    document["result"]
        .as_array()
        .ok_or_else(|| io::Error::other("the catalogue lists no verbs"))?
        .iter()
        .map(|record| {
            match (
                record["verb"].as_str(),
                record["mutating"].as_bool(),
                record["example"].as_str(),
            ) {
                (Some(verb), Some(mutating), Some(example)) => {
                    Ok((verb.to_owned(), (mutating, example.to_owned())))
                }
                _ => Err(io::Error::other(format!("a catalogue record: {record}"))),
            }
        })
        .collect()
}
