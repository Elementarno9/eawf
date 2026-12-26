//! `eawf lint`: run the repository lints. This build runs one, `no-epoch`,
//! which finds the retired 0.7 term in the sources, the documentation and
//! the message catalogues of the working tree.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use eawf_layout::slash;
use eawf_model::error::ExitCode as Exit;
use serde_json::json;

use super::{DEV5, Invocation, VERSION};
use crate::cli::{print_envelope, print_text};
use crate::hub_call;
use crate::usage::{Failure, UsageError};

/// The name of the one lint this build runs.
const LINT_NAME: &str = "no-epoch";

/// The retired term, matched case-insensitively. Built from two parts so
/// that this file does not spell it.
const TERM: &str = concat!("ep", "och");

/// The folders of the working tree the lint reads, recursively: the crates,
/// whose sources hold the message catalogues, and the documentation.
const SCANNED: [&str; 2] = ["crates", "docs"];

/// Spellings that hold the term but name something else, each blanked out
/// before a line is matched.
const ALLOWED_TOKENS: [&str; 5] = [
    // Time units of reproducible builds and of the standard library.
    "SOURCE_DATE_EPOCH",
    "source_date_epoch",
    "UNIX_EPOCH",
    "Unix epoch",
    // The flag installed 0.7.1 hook scripts still pass, which hook run
    // accepts and ignores.
    "--target-epoch",
];

/// Files and folders, a folder ending with `/`, relative to the working
/// tree with `/` separators, that must spell the term.
const ALLOWED_PATHS: [&str; 11] = [
    // The importer's reader names the 0.7 files and fields.
    "crates/eawf-store/src/import/legacy/",
    // The importer's fixtures: 0.7 trees as they were captured.
    "crates/eawf-store/tests/fixtures/legacy/",
    // The parity corpus and its self-check recording: 0.7.4 requests and
    // answers as they were recorded.
    "crates/eawf-hub/tests/parity/fixtures/corpus/",
    "crates/eawf-hub/tests/parity/fixtures/self-check/",
    // A PlanRevision submission stored by 0.7.4, kept verbatim.
    "crates/eawf-model/tests/fixtures/plan/submit-plan-0.7.4.json",
    // Regression ledger rows that quote 0.7 incidents verbatim.
    "crates/xtask/tests/fixtures/ledger/s1a-rows.jsonl",
    // The layout constants name the 0.7 opt-in file the importer removes.
    "crates/eawf-layout/src/paths.rs",
    // The preflight tests refuse a release that ships the 0.7 paths.
    "crates/eawf-release/tests/preflight.rs",
    // The entry checks refuse a commit that stages the 0.7 paths.
    "crates/xtask/tests/entry_checks.rs",
    // The lint names itself and the term it finds.
    "crates/eawf-cli/src/verbs/lint.rs",
    // The lint's tests are named after it and hold its fire-proof text.
    "crates/eawf-cli/tests/e2e/import_lint.rs",
];

/// The file name whose every copy is skipped: a changelog records the
/// releases that used the term.
const ALLOWED_FILE_NAME: &str = "CHANGELOG.md";

/// Arguments of `eawf lint`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The lints to run; every lint when none is named.
    #[arg(value_name = "check")]
    pub checks: Vec<String>,

    /// Report findings and change no file.
    #[arg(long)]
    pub check: bool,

    /// Accept the current findings into the baseline.
    #[arg(long)]
    pub accept_new: bool,

    /// The baseline file of accepted findings.
    #[arg(long, value_name = "BASELINE")]
    pub baseline: Option<PathBuf>,
}

/// Runs `eawf lint` over the working tree the repository home lies in:
/// `EAWF_ROOT`, else the checkout `-w` names, else the current directory.
///
/// Prints one line per finding, `no-epoch: <path>:<line>: "<term>" is not
/// an eawf term`, on stdout, or with `--json` an envelope with no finding.
/// `--check` changes nothing, as the lint never writes.
///
/// # Errors
///
/// Returns a usage error for a lint this build does not run and for
/// `--accept-new` and `--baseline`, which it does not hold;
/// [`Failure::Exit`] with exit 1 when there is a finding, after printing
/// the findings, or with `--json` a refusal naming each one; and a defect
/// when the current directory or a folder cannot be read.
pub fn handle(args: Args, invocation: &Invocation) -> Result<(), Failure> {
    if let Some(flag) = [
        (args.accept_new, "--accept-new"),
        (args.baseline.is_some(), "--baseline"),
    ]
    .into_iter()
    .find_map(|(given, flag)| given.then_some(flag))
    {
        return Err(UsageError {
            message: format!("eawf lint {flag} has no handler in this build"),
            entity_ref: Some(flag.to_owned()),
            remediation: format!("not built in {VERSION}; planned for {DEV5}"),
        }
        .into());
    }
    if let Some(unknown) = args.checks.iter().find(|check| *check != LINT_NAME) {
        return Err(UsageError {
            message: format!("unknown lint: {unknown}"),
            entity_ref: Some(unknown.clone()),
            remediation: format!("this build runs the lint {LINT_NAME}"),
        }
        .into());
    }
    let root = working_tree(&hub_call::repo_home(invocation)?);
    let findings = scan(&root)
        .map_err(|(path, error)| Failure::Defect(format!("{}: {error}", path.display())))?;
    if invocation.json {
        if !findings.is_empty() {
            let places: Vec<String> = findings
                .iter()
                .map(|finding| format!("{}:{}", finding.path, finding.line))
                .collect();
            return Err(hub_call::refuse_exit(
                invocation,
                Exit::UserError,
                &format!(
                    "{LINT_NAME}: {} findings: {}",
                    places.len(),
                    places.join(", ")
                ),
            ));
        }
        print_envelope("lint", json!({ "findings": [] }))?;
    } else {
        print_text(
            &findings
                .iter()
                .map(|finding| {
                    format!(
                        "{LINT_NAME}: {}:{}: \"{TERM}\" is not an eawf term\n",
                        finding.path, finding.line
                    )
                })
                .collect::<String>(),
        );
    }
    if findings.is_empty() {
        Ok(())
    } else {
        Err(Failure::Exit(Exit::UserError))
    }
}

/// Returns the top of the working tree `home` lies in: the nearest folder
/// at or above it holding `.git`, which a linked worktree holds as a file;
/// `home` itself outside git.
fn working_tree(home: &Path) -> PathBuf {
    home.ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(home)
        .to_path_buf()
}

/// One line that names the term.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Finding {
    /// The file, relative to the working tree, with `/` separators.
    path: String,
    /// The line, from 1.
    line: usize,
}

/// Reads every file under the scanned folders of `root` that decodes as
/// UTF-8 and lies outside the allowed paths, in path order, and returns
/// each line that names the term. A scanned folder that does not exist
/// holds nothing.
///
/// # Errors
///
/// Returns the folder or file that cannot be read, with the reason.
fn scan(root: &Path) -> Result<Vec<Finding>, (PathBuf, io::Error)> {
    let mut findings = Vec::new();
    let mut files = Vec::new();
    for folder in SCANNED {
        collect(&root.join(folder), &mut files)?;
    }
    files.sort();
    for file in files {
        let Some(relative) = file
            .strip_prefix(root)
            .ok()
            .and_then(|relative| slash(relative).ok())
        else {
            continue;
        };
        if allowed(&relative) {
            continue;
        }
        let bytes = fs::read(&file).map_err(|error| (file.clone(), error))?;
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        findings.extend(
            text.lines()
                .enumerate()
                .filter(|(_, line)| names_the_term(line))
                .map(|(index, _)| Finding {
                    path: relative.clone(),
                    line: index + 1,
                }),
        );
    }
    Ok(findings)
}

/// Adds every file under `dir` to `files`, following no link.
fn collect(dir: &Path, files: &mut Vec<PathBuf>) -> Result<(), (PathBuf, io::Error)> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err((dir.to_path_buf(), error)),
    };
    for entry in entries {
        let entry = entry.map_err(|error| (dir.to_path_buf(), error))?;
        let kind = entry.file_type().map_err(|error| (entry.path(), error))?;
        if kind.is_dir() {
            collect(&entry.path(), files)?;
        } else if kind.is_file() {
            files.push(entry.path());
        }
    }
    Ok(())
}

/// Whether the file at `relative` is skipped whole.
fn allowed(relative: &str) -> bool {
    relative.rsplit('/').next() == Some(ALLOWED_FILE_NAME)
        || ALLOWED_PATHS
            .iter()
            .any(|path| relative == *path || (path.ends_with('/') && relative.starts_with(path)))
}

/// Whether `line` names the term once the allowed spellings are blanked.
fn names_the_term(line: &str) -> bool {
    let blanked = ALLOWED_TOKENS
        .iter()
        .fold(line.to_owned(), |line, token| line.replace(token, " "));
    blanked.to_ascii_lowercase().contains(TERM)
}

#[cfg(test)]
mod tests {
    use super::{allowed, names_the_term};

    #[test]
    fn names_the_term_in_any_case_and_skips_the_allowed_spellings() {
        let term = ["ep", "och"].concat();
        assert!(names_the_term(&format!("schema {term} 2")));
        assert!(names_the_term(&term.to_uppercase()));
        assert!(names_the_term(&format!("{term}{term}")));
        assert!(!names_the_term(
            "SystemTime::UNIX_EPOCH and SOURCE_DATE_EPOCH"
        ));
        assert!(!names_the_term("source_date_epoch, the Unix epoch"));
        assert!(names_the_term("eawf lint no-epoch"));
        assert!(!names_the_term(""));
        assert!(names_the_term(&format!("UNIX_EPOCH then {term}")));
        assert!(!names_the_term(&format!("hook run --target-{term} 2")));
        assert!(names_the_term(&format!("--target {term}")));
    }

    #[test]
    fn allowed_skips_changelogs_and_only_the_listed_paths() {
        assert!(allowed("CHANGELOG.md"));
        assert!(allowed("crates/eawf-x/CHANGELOG.md"));
        assert!(!allowed("docs/CHANGELOG.md.bak"));
        assert!(allowed("crates/eawf-store/src/import/legacy/rows.rs"));
        assert!(!allowed("crates/eawf-store/src/import/legacy"));
        assert!(!allowed("crates/eawf-store/src/import/run.rs"));
        assert!(allowed("crates/eawf-store/tests/fixtures/legacy/README.md"));
        assert!(!allowed("crates/eawf-store/tests/fixtures/repo/x.json"));
        assert!(allowed(
            "crates/eawf-hub/tests/parity/fixtures/corpus/F1/X001.json"
        ));
        assert!(allowed(
            "crates/eawf-hub/tests/parity/fixtures/self-check/F1/X001.json"
        ));
        assert!(!allowed(
            "crates/eawf-hub/tests/parity/fixtures/trees/x.json"
        ));
        assert!(allowed(
            "crates/eawf-model/tests/fixtures/plan/submit-plan-0.7.4.json"
        ));
        assert!(!allowed("crates/eawf-model/tests/fixtures/plan/x.json"));
        assert!(allowed("crates/xtask/tests/fixtures/ledger/s1a-rows.jsonl"));
        assert!(!allowed("crates/xtask/tests/fixtures/ledger/proved.jsonl"));
        assert!(!allowed("crates/demo/tests/fixtures/x.json"));
        assert!(allowed("crates/eawf-layout/src/paths.rs"));
        assert!(!allowed("crates/eawf-layout/src/paths.rs.orig"));
        assert!(!allowed("crates/eawf-layout/src/repo.rs"));
        assert!(allowed("crates/eawf-cli/src/verbs/lint.rs"));
        assert!(allowed("crates/eawf-cli/tests/e2e/import_lint.rs"));
    }
}
