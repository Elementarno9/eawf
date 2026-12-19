//! A clone with `core.autocrlf=true` checks out every committed `.ea/` file
//! byte-identical to what the store wrote, because the managed
//! `.gitattributes` block unsets `text` under `.ea/`. The conversion runs on
//! every system, so the check runs everywhere, not only on Windows.

use std::error::Error;
use std::fs;
use std::io;
use std::path::Path;
use std::process::Command;

use eawf_layout::{Class, CommittedWriter, GITATTRIBUTES_BLOCK, GITIGNORE_BLOCK, Repo};
use eawf_model::decision::{DecisionRow, RowOrigin};
use eawf_model::error::DomainError;
use eawf_model::seal::Seal;
use eawf_store::committed::{append_decisions, write_file, write_seal};

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// A seal in the spec 02 pretty form, several lines long.
const SEAL: &str = r#"{
 "format": 2,
 "milestone": "MLS-0001",
 "track": "TRK-CORE",
 "plan": {"revision": "PRV-0001", "approved_at": "2027-01-14T09:12:40Z"},
 "tasks": [
  {"key": "ABC-0001", "status": "COMPLETED", "criteria": [["c1", "met"]]},
  {"key": "ABC-0002", "status": "DROPPED", "criteria": [["c1", "not_attempted"]]}
 ],
 "approvals": [],
 "corrections": [],
 "abandoned": [],
 "high": {"milestone": 1, "batch": 1, "task": 2, "plan": 1, "decision": 2, "question": 0}
}
"#;

/// Two Decision rows, the first as the importer writes it.
const DECISIONS: [&str; 2] = [
    r#"{"key": "D1", "at": "2027-01-10T16:40:02Z", "title": "Keep the legacy ruling", "ruling": "", "supersedes": [], "by": "operator"}"#,
    r#"{"key": "D2", "at": "2027-01-11T16:40:02Z", "title": "Keep one cache database per repository", "ruling": "One SQLite file per repository.", "supersedes": ["D1"], "by": "operator:OP-0001"}"#,
];

/// The four committed paths.
const COMMITTED: [&str; 4] = [
    ".ea/config.toml",
    ".ea/rules.yaml",
    ".ea/state/MLS-0001.json",
    ".ea/state/decisions.jsonl",
];

/// Runs git in `dir` with no global or system configuration, no hooks and
/// a fixed identity, so the machine's own git setup cannot change the
/// fixture, and fails unless it succeeds.
fn git(dir: &Path, args: &[&str]) -> io::Result<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "user.name=eawf test",
            "-c",
            "user.email=test@example.invalid",
        ])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", dir.join("no-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()?;
    if output.status.success() {
        return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    Err(io::Error::other(format!(
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    )))
}

/// A model refusal as a test failure; the model's error type is not a
/// standard error.
fn model(error: DomainError) -> Box<dyn Error> {
    error.message.into()
}

#[test]
fn crlf_checkout_keeps_every_committed_file_byte_identical() -> TestResult {
    let dir = tempfile::tempdir()?;
    let source = dir.path().join("source");
    let repo = Repo {
        main_root: source.clone(),
        class: Class::Managed,
    };
    fs::create_dir_all(&source)?;
    git(&source, &["init", "-q", "-b", "main"])?;
    write_file(
        &repo,
        Path::new(".ea/config.toml"),
        b"schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
        Some(&CommittedWriter::init()),
    )?;
    write_file(
        &repo,
        Path::new(".ea/rules.yaml"),
        b"rules:\n  - id: keep-lines\n    level: must\n",
        Some(&CommittedWriter::rules()),
    )?;
    let token = CommittedWriter::import();
    write_seal(&repo, &Seal::parse(SEAL).map_err(model)?, &token)?;
    let rows: Vec<DecisionRow> = DECISIONS
        .iter()
        .map(|line| DecisionRow::parse(line, RowOrigin::Importer))
        .collect::<Result<_, _>>()
        .map_err(model)?;
    append_decisions(&repo, &rows, RowOrigin::Importer, &token)?;
    fs::write(source.join(".gitattributes"), GITATTRIBUTES_BLOCK)?;
    fs::write(source.join(".gitignore"), GITIGNORE_BLOCK)?;
    // A text file outside `.ea/`, which the clone must convert, proves the
    // conversion is on.
    fs::write(source.join("notes.txt"), "one\ntwo\n")?;
    git(&source, &["add", "-A"])?;
    git(&source, &["commit", "-q", "-m", "seed"])?;

    git(
        dir.path(),
        &["clone", "-q", "-c", "core.autocrlf=true", "source", "clone"],
    )?;
    let clone = dir.path().join("clone");
    assert_eq!(fs::read(clone.join("notes.txt"))?, b"one\r\ntwo\r\n");
    for rel in COMMITTED {
        let written = fs::read(source.join(rel))?;
        assert!(
            written.contains(&b'\n') && !written.contains(&b'\r'),
            "{rel}"
        );
        assert_eq!(fs::read(clone.join(rel))?, written, "{rel} changed");
    }
    assert_eq!(
        fs::read_to_string(clone.join(".ea/state/MLS-0001.json"))?,
        SEAL
    );
    Ok(())
}
