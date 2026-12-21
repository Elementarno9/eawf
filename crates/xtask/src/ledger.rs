//! `cargo xtask ledger`: checks the regression ledger rows of one stage.
//!
//! The ledger holds one JSON row per old defect, identified by its `source`.
//! Every line of the file is held to the closed row schema, but only the rows
//! of the selected stage must carry their proof, so a later stage's row that
//! still names a spec section never fails an earlier stage's exit.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use serde::Deserialize;
use serde::de::IgnoredAny;

/// The ledger stays machine-local, so it is looked up under the workspace
/// root rather than committed beside the code.
const DEFAULT_LEDGER: &str = ".ea/local/parity/regression-ledger.jsonl";

const SUMMARY_MAX_CHARS: usize = 200;

/// Arguments of `cargo xtask ledger`.
#[derive(Debug, clap::Args)]
pub struct Args {
    #[command(subcommand)]
    command: LedgerCommand,
}

#[derive(Debug, clap::Subcommand)]
enum LedgerCommand {
    /// Check that every ledger row of one stage has its proof.
    Check(CheckArgs),
}

#[derive(Debug, clap::Args)]
struct CheckArgs {
    /// The stage whose rows are checked.
    #[arg(long, value_enum)]
    stage: Stage,
    /// The ledger file [default: .ea/local/parity/regression-ledger.jsonl
    /// under the workspace root].
    #[arg(long)]
    ledger: Option<PathBuf>,
    /// A saved `cargo nextest list --message-format json` output, read
    /// instead of running nextest over the workspace.
    #[arg(long)]
    nextest_list: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, clap::ValueEnum)]
enum Stage {
    #[serde(rename = "S1a")]
    #[value(name = "S1a")]
    S1a,
    #[serde(rename = "S1b")]
    #[value(name = "S1b")]
    S1b,
    #[serde(rename = "S2")]
    #[value(name = "S2")]
    S2,
    #[serde(rename = "S3")]
    #[value(name = "S3")]
    S3,
    #[serde(rename = "S5")]
    #[value(name = "S5")]
    S5,
    /// A dropped feature's row, which no stage exit checks.
    #[serde(rename = "dropped")]
    #[value(skip)]
    Dropped,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CauseClass {
    Language,
    Design,
    Process,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Disposition {
    ImpossibleByConstruction,
    CoveredByTest,
    FeatureDropped,
    AcceptedGap,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Row {
    source: String,
    summary: String,
    #[expect(
        dead_code,
        reason = "parsed to hold the field to its closed value set; no check reads it"
    )]
    cause_class: CauseClass,
    disposition: Disposition,
    proof: String,
    stage: Stage,
}

/// The part of nextest's list output the check reads. Nextest owns this
/// format and adds fields between releases, so unknown fields are accepted.
#[derive(Debug, Deserialize)]
struct NextestList {
    #[serde(rename = "rust-suites")]
    rust_suites: BTreeMap<String, Suite>,
}

#[derive(Debug, Deserialize)]
struct Suite {
    testcases: BTreeMap<String, IgnoredAny>,
}

/// Where nextest lists the test a `covered_by_test` proof names.
struct TestRef<'a> {
    /// The repository-relative `.rs` file the proof names.
    path: &'a str,
    binary_id: String,
    test: &'a str,
    /// A test under `tests/` is listed by its own name; one under `src/` is
    /// listed by its module path, so only its last segments must match.
    exact: bool,
    /// The file is a module of a folder test target such as `tests/e2e/`,
    /// so the test name starts with the file's module.
    in_folder_target: bool,
}

impl TestRef<'_> {
    fn is_listed_in(&self, list: &NextestList) -> bool {
        list.rust_suites.get(&self.binary_id).is_some_and(|suite| {
            suite.testcases.keys().any(|name| {
                name == self.test
                    || (!self.exact
                        && name
                            .strip_suffix(self.test)
                            .is_some_and(|head| head.ends_with("::")))
            })
        })
    }
}

/// A stage row whose proof names a test file that exists, waiting for the
/// nextest list.
struct Lookup<'a> {
    line: usize,
    source: &'a str,
    test: TestRef<'a>,
}

/// What one stage check found.
struct Outcome {
    /// The number of rows of the stage.
    checked: usize,
    /// The rows proved only by a `cfg(windows)` test's source, because
    /// this host builds no such test.
    unverified: Vec<String>,
    /// The rows that lack their proof; empty when every row is proved.
    findings: Vec<String>,
}

/// Runs `cargo xtask ledger`.
///
/// Prints one note per row proved only by a `cfg(windows)` test's source
/// on standard output, then each finding on standard error, naming the
/// failing row by its source and line, or a one-line pass summary on
/// standard output that also counts the rows unverified on this host.
///
/// Returns exit status 0 when every row of the stage is proved, 1 when the
/// file breaks the row schema, repeats a source or a stage row lacks its
/// proof, and 2 when the ledger or the nextest list cannot be read.
pub fn run(args: Args) -> ExitCode {
    let LedgerCommand::Check(check) = args.command;
    match check_stage(&check) {
        Ok(outcome) => {
            for note in &outcome.unverified {
                println!("ledger: {note}");
            }
            if outcome.findings.is_empty() {
                let unverified = match outcome.unverified.len() {
                    0 => String::new(),
                    count => format!(", {count} unverified on this host"),
                };
                println!(
                    "ledger: stage {:?}: {} rows proved{unverified}",
                    check.stage, outcome.checked
                );
                ExitCode::SUCCESS
            } else {
                for finding in outcome.findings {
                    eprintln!("ledger: {finding}");
                }
                ExitCode::from(1)
            }
        }
        Err(message) => {
            eprintln!("ledger: {message}");
            ExitCode::from(2)
        }
    }
}

/// Checks the ledger named by `check` for its stage.
///
/// # Errors
///
/// Returns a message when the ledger or the nextest list cannot be read or
/// the list is not nextest's JSON output.
fn check_stage(check: &CheckArgs) -> Result<Outcome, String> {
    let root = workspace_root();
    let ledger = check
        .ledger
        .clone()
        .unwrap_or_else(|| root.join(DEFAULT_LEDGER));
    let text = fs::read_to_string(&ledger)
        .map_err(|error| format!("cannot read ledger {}: {error}", ledger.display()))?;
    let (rows, mut findings) = parse_ledger(&text);

    let mut checked = 0;
    let mut lookups = Vec::new();
    for (line, row) in rows.iter().filter(|(_, row)| row.stage == check.stage) {
        checked += 1;
        let source = row.source.as_str();
        if row.proof.is_empty() {
            findings.push(format!("{source} (line {line}): empty proof"));
        } else if row.disposition == Disposition::CoveredByTest {
            match parse_test_proof(&row.proof, &root) {
                None => findings.push(format!(
                    "{source} (line {line}): proof {:?} is not <repo-relative .rs path>::<test name>",
                    row.proof
                )),
                Some(test) if !root.join(test.path).is_file() => findings.push(format!(
                    "{source} (line {line}): test file {} does not exist",
                    test.path
                )),
                Some(test) => lookups.push(Lookup {
                    line: *line,
                    source,
                    test,
                }),
            }
        }
    }

    // Listing the workspace's tests builds every test binary, so it runs
    // only when a row still needs it.
    let mut unverified = Vec::new();
    if !lookups.is_empty() {
        let list = nextest_list(check.nextest_list.as_deref(), &root)?;
        for lookup in lookups
            .iter()
            .filter(|lookup| !lookup.test.is_listed_in(&list))
        {
            // Another host does not build a Windows-only test, so off
            // Windows its source is the most that can be checked.
            if !cfg!(windows) && lookup.test.is_windows_only(&root) {
                unverified.push(format!(
                    "{} (line {}): {} is cfg(windows); found in {}, unverified on this host",
                    lookup.source, lookup.line, lookup.test.test, lookup.test.path
                ));
            } else {
                findings.push(format!(
                    "{} (line {}): nextest list shows no test {} in binary {}",
                    lookup.source, lookup.line, lookup.test.test, lookup.test.binary_id
                ));
            }
        }
    }
    Ok(Outcome {
        checked,
        unverified,
        findings,
    })
}

/// The workspace this xtask was built from; proof paths are relative to it.
fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Parses every line of the ledger against the closed row schema.
///
/// Returns the rows that parsed, each with its 1-based line number, and one
/// finding per line that did not and per repeated source.
fn parse_ledger(text: &str) -> (Vec<(usize, Row)>, Vec<String>) {
    let mut rows = Vec::new();
    let mut findings = Vec::new();
    let mut first_line = HashMap::new();
    for (index, text) in text.lines().enumerate() {
        let line = index + 1;
        match parse_row(text) {
            Ok(row) => {
                if let Some(first) = first_line.get(&row.source) {
                    findings.push(format!(
                        "duplicate source {} on lines {first} and {line}",
                        row.source
                    ));
                } else {
                    first_line.insert(row.source.clone(), line);
                }
                rows.push((line, row));
            }
            Err(message) => findings.push(format!("line {line}: {message}")),
        }
    }
    (rows, findings)
}

/// Parses one ledger line into a row.
///
/// # Errors
///
/// Returns a message when the line is not a JSON object of the row schema,
/// its source has none of the three forms, or its summary runs past 200
/// characters.
fn parse_row(text: &str) -> Result<Row, String> {
    // serde also reads a struct from a JSON array of its field values, which
    // the one-object-per-line format does not allow.
    if !text.trim_start().starts_with('{') {
        return Err("a row is one JSON object".to_owned());
    }
    let row: Row = serde_json::from_str(text).map_err(|error| error.to_string())?;
    if !is_source(&row.source) {
        return Err(format!(
            "source {:?} is not changelog:<version>:<line>, rc2:<finding> or memory:<note>[#<n>]",
            row.source
        ));
    }
    let chars = row.summary.chars().count();
    if chars > SUMMARY_MAX_CHARS {
        return Err(format!(
            "summary of {} has {chars} characters, more than {SUMMARY_MAX_CHARS}",
            row.source
        ));
    }
    Ok(row)
}

/// Whether `source` reads `changelog:<version>:<line>`, `rc2:<finding>` or
/// `memory:<note>` with an optional `#<n>` suffix.
fn is_source(source: &str) -> bool {
    if let Some(rest) = source.strip_prefix("changelog:") {
        rest.split_once(':')
            .is_some_and(|(version, line)| is_name(version) && is_positive(line))
    } else if let Some(finding) = source.strip_prefix("rc2:") {
        is_name(finding)
    } else if let Some(rest) = source.strip_prefix("memory:") {
        match rest.split_once('#') {
            Some((note, n)) => is_name(note) && is_positive(n),
            None => is_name(rest),
        }
    } else {
        false
    }
}

fn is_name(text: &str) -> bool {
    !text.is_empty()
        && !text
            .chars()
            .any(|c| c.is_whitespace() || c == ':' || c == '#')
}

fn is_positive(text: &str) -> bool {
    !text.starts_with('0') && !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
}

/// Reads a `covered_by_test` proof `<repo-relative .rs path>::<test name>`
/// of the workspace at `root`.
///
/// Returns `None` when the proof has another shape, or its path is none
/// of `crates/<crate>/tests/<stem>.rs` (binary id `<crate>::<stem>`),
/// `crates/<crate>/tests/<target>/<module>.rs` with a test named
/// `<module>::...` (binary id `<crate>::<target>`), or a file under
/// `crates/<crate>/src/` (see [`src_binary_id`]).
fn parse_test_proof<'a>(proof: &'a str, root: &Path) -> Option<TestRef<'a>> {
    let split = proof.find(".rs::")? + ".rs".len();
    let (path, test) = (&proof[..split], &proof[split + "::".len()..]);
    if test.is_empty()
        || test.chars().any(char::is_whitespace)
        || path
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return None;
    }
    let (krate, inside) = path.strip_prefix("crates/")?.split_once('/')?;
    if let Some(file) = inside.strip_prefix("tests/") {
        let stem = file.strip_suffix(".rs")?;
        let (binary_id, in_folder_target) = match stem.split_once('/') {
            None => (format!("{krate}::{stem}"), false),
            Some((target, module)) => {
                // `main.rs` is the target's root and `mod.rs` a shared
                // helper module; neither is a module file of the target.
                if module.contains('/')
                    || module == "main"
                    || module == "mod"
                    || !test
                        .strip_prefix(module)
                        .is_some_and(|rest| rest.starts_with("::"))
                {
                    return None;
                }
                (format!("{krate}::{target}"), true)
            }
        };
        Some(TestRef {
            path,
            binary_id,
            test,
            exact: true,
            in_folder_target,
        })
    } else {
        inside.strip_prefix("src/").map(|file| TestRef {
            path,
            binary_id: src_binary_id(root, krate, file),
            test,
            exact: false,
            in_folder_target: false,
        })
    }
}

/// The binary nextest lists the unit tests of `file`, a path under
/// `crates/<krate>/src/`, in: the crate's `src/main.rs` binary target for
/// `main.rs` itself and for the files of every module `main.rs` declares,
/// the library `<krate>` for any other file.
fn src_binary_id(root: &Path, krate: &str, file: &str) -> String {
    let manifest_dir = root.join("crates").join(krate);
    let top = file.split('/').next().unwrap_or(file);
    let module = top.strip_suffix(".rs").unwrap_or(top);
    let in_main = module == "main"
        || fs::read_to_string(manifest_dir.join("src/main.rs")).is_ok_and(|text| {
            let declaration = format!("mod {module};");
            text.lines().any(|line| {
                let line = line.trim();
                line.strip_prefix("pub(crate) ")
                    .or_else(|| line.strip_prefix("pub "))
                    .unwrap_or(line)
                    == declaration
            })
        });
    if !in_main {
        return krate.to_owned();
    }
    // Cargo names the binary of `src/main.rs` after the package unless a
    // `[[bin]]` entry with that path names it.
    let named = fs::read_to_string(manifest_dir.join("Cargo.toml"))
        .ok()
        .and_then(|text| text.parse::<toml::Table>().ok())
        .and_then(|manifest| {
            manifest
                .get("bin")?
                .as_array()?
                .iter()
                .find(|bin| bin.get("path").and_then(toml::Value::as_str) == Some("src/main.rs"))?
                .get("name")?
                .as_str()
                .map(str::to_owned)
        });
    format!("{krate}::bin/{}", named.as_deref().unwrap_or(krate))
}

impl TestRef<'_> {
    /// Whether the proof's file at `root` holds the named test function
    /// inside a `cfg(windows)` item: the file's own `#![cfg(windows)]` or
    /// an inline `#[cfg(windows)]` module the test name passes through.
    ///
    /// Items are found by their rustfmt layout: an inline module ends at
    /// the first closing brace at its own indent.
    fn is_windows_only(&self, root: &Path) -> bool {
        const CFG: &str = "#[cfg(windows)]";
        let Ok(text) = fs::read_to_string(root.join(self.path)) else {
            return false;
        };
        let mut windows = text.lines().any(|line| line == "#![cfg(windows)]");
        let mut segments: Vec<&str> = self.test.split("::").collect();
        // A folder target's file is its module; the name passes through it
        // before any inline module.
        if self.in_folder_target {
            segments.remove(0);
        }
        let Some((function, modules)) = segments.split_last() else {
            return false;
        };
        let all: Vec<&str> = text.lines().collect();
        let mut lines = all.as_slice();
        let mut indent = String::new();
        for module in modules {
            let opening = format!("{indent}mod {module} {{");
            let closing = format!("{indent}}}");
            let Some(start) = lines.iter().position(|line| *line == opening) else {
                return false;
            };
            windows |= attributes(lines, start).any(|line| line == CFG);
            let Some(length) = lines[start + 1..].iter().position(|line| *line == closing) else {
                return false;
            };
            lines = &lines[start + 1..start + 1 + length];
            indent.push_str("    ");
        }
        let heads = [
            format!("{indent}fn {function}("),
            format!("{indent}async fn {function}("),
        ];
        lines.iter().enumerate().any(|(at, line)| {
            windows
                && heads.iter().any(|head| line.starts_with(head.as_str()))
                && attributes(lines, at).any(is_test_attribute)
        })
    }
}

/// The trimmed attribute lines directly above the item on line `at`,
/// passing over its doc comments.
fn attributes<'a>(lines: &'a [&'a str], at: usize) -> impl Iterator<Item = &'a str> {
    lines[..at]
        .iter()
        .rev()
        .map(|line| line.trim())
        .take_while(|line| line.starts_with("#[") || line.starts_with("//"))
        .filter(|line| line.starts_with("#["))
}

/// Whether `attribute`, one trimmed attribute line, marks a test:
/// `#[test]` or a runtime's `#[<path>::test]`, with or without arguments.
fn is_test_attribute(attribute: &str) -> bool {
    attribute
        .strip_prefix("#[")
        .and_then(|rest| rest.split(['(', ']']).next())
        .is_some_and(|path| path == "test" || path.ends_with("::test"))
}

/// Loads the test list from `saved`, or runs `cargo nextest list` over the
/// workspace at `root` when no file is given.
///
/// # Errors
///
/// Returns a message when the file cannot be read, nextest cannot start or
/// fails, or the output is not nextest's JSON list.
fn nextest_list(saved: Option<&Path>, root: &Path) -> Result<NextestList, String> {
    let (origin, json) = match saved {
        Some(path) => (
            path.display().to_string(),
            fs::read(path)
                .map_err(|error| format!("cannot read nextest list {}: {error}", path.display()))?,
        ),
        None => {
            let output = Command::new("cargo")
                .args([
                    "nextest",
                    "list",
                    "--workspace",
                    "--locked",
                    "--message-format",
                    "json",
                ])
                .current_dir(root)
                .stderr(Stdio::inherit())
                .output()
                .map_err(|error| format!("cannot start cargo nextest list: {error}"))?;
            if !output.status.success() {
                return Err(format!("cargo nextest list failed with {}", output.status));
            }
            ("cargo nextest list".to_owned(), output.stdout)
        }
    };
    serde_json::from_slice(&json)
        .map_err(|error| format!("{origin} is not a nextest JSON list: {error}"))
}
