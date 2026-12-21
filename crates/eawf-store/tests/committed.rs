//! The committed tier: the guard that refuses a committed write without the
//! committed-writer token, the write-once seals in their pretty form, the
//! append-only Decision file with its ruling rules, and the one reader over
//! both tiers.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Display;
use std::fs;
use std::path::{Path, PathBuf};

use eawf_layout::{Class, CommittedWriter, Instance, Repo, Verb};
use eawf_model::decision::{DecisionBy, DecisionRow, RowOrigin};
use eawf_model::error::{DomainError, ErrorCode, ExitCode};
use eawf_model::keys::{DecisionKey, MilestoneKey, ProjectCode, RunKey, TaskKey};
use eawf_model::seal::{Seal, Version};
use eawf_model::status::{Lifecycle as _, RunStatus, TaskStatus};
use eawf_store::committed::{
    CommittedRefusal, Tiers, append_decisions, read, write_file, write_seal,
};
use eawf_store::error::StoreError;
use eawf_store::log::{Log, NewRecord};
use eawf_store::record::{Body, Payload, RunStatusSet, TaskStatusSet, WriterInfo};
use eawf_store::writer::Writer;
use tempfile::TempDir;

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// The seal example of spec 02, in its pretty form.
const SEAL_EXAMPLE: &str = r#"{
 "format": 2,
 "milestone": "MLS-0012",
 "track": "TRK-CORE",
 "plan": {"revision": "PRV-0031", "approved_at": "2027-01-14T09:12:40Z"},
 "tasks": [
  {"key": "ABC-0141", "status": "COMPLETED", "criteria": [["c1", "met"], ["c2", "met"], ["c3", "met"]]},
  {"key": "ABC-0142", "status": "COMPLETED", "criteria": [["c1", "met"], ["c2", "unmet"]]},
  {"key": "ABC-0143", "status": "DROPPED", "criteria": [["c1", "not_attempted"]]}
 ],
 "approvals": [
  {"kind": "accept", "ref": "MLS-0011", "choice": "accept", "at": "2027-01-09T11:20:05Z", "by": "setting:approvals.accept=auto_when_green"},
  {"kind": "release", "ref": "0.3.0", "choice": "approve", "at": "2027-01-09T11:42:37Z", "by": "operator:OP-0001"},
  {"kind": "plan", "ref": "PRV-0031", "choice": "approve", "at": "2027-01-14T09:12:40Z", "by": "operator:OP-0001"},
  {"kind": "fork", "ref": "ACT-0044", "choice": ["b"], "added": [], "at": "2027-01-15T10:02:11Z", "by": "window:approvals.forks=recommended_after"},
  {"kind": "ship_open", "ref": "MLS-0012", "choice": "approve", "at": "2027-01-16T17:03:11Z", "by": "operator:OP-0001"}
 ],
 "corrections": [],
 "abandoned": [],
 "high": {"milestone": 12, "batch": 43, "task": 143, "plan": 31, "decision": 17, "question": 44}
}
"#;

/// The Decision row example of spec 02.
const DECISION_EXAMPLE: &str = r#"{"key": "D17", "at": "2027-01-10T16:40:02Z", "title": "Keep one cache database per repository", "ruling": "The derived cache is one SQLite file per repository; the log stays the only truth.", "supersedes": ["D9"], "by": "operator:OP-0001"}"#;

/// A managed repository in a temporary folder.
struct Fixture {
    _dir: TempDir,
    repo: Repo,
}

impl Fixture {
    fn new() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };
        Ok(Self { _dir: dir, repo })
    }

    /// A repository holding all four committed files, each written by the
    /// verb allowed to write it.
    fn with_committed_files() -> Result<Self, Box<dyn Error>> {
        let fixture = Self::new()?;
        let repo = &fixture.repo;
        write_file(
            repo,
            Path::new(".ea/config.toml"),
            b"schema_version = \"2.0\"\n",
            Some(&CommittedWriter::init()),
        )?;
        write_file(
            repo,
            Path::new(".ea/rules.yaml"),
            b"rules: []\n",
            Some(&CommittedWriter::rules()),
        )?;
        write_seal(repo, &seal("MLS-0012")?, &CommittedWriter::ship_open())?;
        append_decisions(
            repo,
            &[decision("D17", "Ruled.", None)?],
            &CommittedWriter::ship_open(),
        )?;
        Ok(fixture)
    }

    fn path(&self, rel: &str) -> PathBuf {
        self.repo.main_root.join(rel)
    }

    /// Every file under the repository's `.ea/` with its bytes.
    fn ea_files(&self) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
        let mut files = BTreeMap::new();
        collect(&self.path(".ea"), &mut files)?;
        Ok(files)
    }
}

fn collect(dir: &Path, files: &mut BTreeMap<PathBuf, Vec<u8>>) -> Result<(), Box<dyn Error>> {
    if !dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            collect(&path, files)?;
        } else {
            files.insert(path.clone(), fs::read(&path)?);
        }
    }
    Ok(())
}

/// The spec 02 seal example renamed to `key`.
fn seal(key: &str) -> Result<Seal, Box<dyn Error>> {
    let mut seal = Seal::parse(SEAL_EXAMPLE).map_err(model)?;
    seal.milestone = key.parse::<MilestoneKey>()?;
    Ok(seal)
}

/// The spec 02 Decision example as `key` with `ruling`, decided by `by`
/// or by its own operator when `by` is `None`.
fn decision(
    key: &str,
    ruling: &str,
    by: Option<DecisionBy>,
) -> Result<DecisionRow, Box<dyn Error>> {
    let mut row = DecisionRow::parse(DECISION_EXAMPLE, RowOrigin::Hub).map_err(model)?;
    row.key = key.parse::<DecisionKey>()?;
    row.ruling = ruling.to_owned();
    if let Some(by) = by {
        row.by = by;
    }
    Ok(row)
}

/// A model refusal as a test failure; the model's error type is not a
/// standard error.
fn model(error: DomainError) -> Box<dyn Error> {
    error.message.into()
}

fn encode(error: &impl Display) -> StoreError {
    StoreError::Encode {
        kind: "fixture",
        reason: error.to_string(),
    }
}

fn writer_info() -> Result<WriterInfo, StoreError> {
    Ok(WriterInfo {
        version: "0.1.0-dev.1".parse::<Version>().map_err(|e| encode(&e))?,
        instance: Instance::parse("default").map_err(|e| encode(&e))?,
    })
}

/// Checks that `result` is the guard's refusal for `reason`, with code
/// `committed_write_refused` and exit 5.
fn assert_refused<T>(result: Result<T, StoreError>, reason: CommittedRefusal) -> TestResult {
    let Err(error) = result else {
        return Err(format!("a write the guard refuses for {reason:?} was taken").into());
    };
    assert!(
        matches!(&error, StoreError::CommittedWriteRefused { reason: found, .. } if *found == reason),
        "{error:?}"
    );
    assert_eq!(error.code(), ErrorCode::CommittedWriteRefused);
    assert_eq!(error.code().exit(), Some(ExitCode::InternalError));
    assert_eq!(ExitCode::InternalError as u8, 5);
    assert!(error.to_string().starts_with("committed_write_refused: "));
    Ok(())
}

/// Checks that `result` is the model refusal `code` with `message`, exit 2.
fn assert_model_refusal(
    result: Result<(), StoreError>,
    code: ErrorCode,
    message: &str,
) -> TestResult {
    let Err(error) = result else {
        return Err(format!("a row refused as {code:?} was appended").into());
    };
    assert!(matches!(&error, StoreError::Refused(_)), "{error:?}");
    assert_eq!(error.code(), code);
    assert_eq!(error.code().exit(), Some(ExitCode::ValidationError));
    assert_eq!(ExitCode::ValidationError as u8, 2);
    assert_eq!(error.to_string(), message);
    Ok(())
}

#[test]
fn committed_write_refused_without_token_for_every_committed_path_writes_nothing() -> TestResult {
    let fixture = Fixture::with_committed_files()?;
    let before = fixture.ea_files()?;
    for rel in [
        ".ea/config.toml",
        ".ea/rules.yaml",
        ".ea/state/MLS-0012.json",
        ".ea/state/decisions.jsonl",
        // A committed path that does not exist yet is not created either.
        ".ea/state/MLS-0099.json",
        "./.ea/./config.toml",
    ] {
        assert_refused(
            write_file(&fixture.repo, Path::new(rel), b"changed\n", None),
            CommittedRefusal::NoToken,
        )?;
    }
    assert_eq!(fixture.ea_files()?, before);
    Ok(())
}

#[test]
fn committed_write_refused_without_token_in_an_empty_repository_creates_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    assert_refused(
        write_file(&fixture.repo, Path::new(".ea/config.toml"), b"x", None),
        CommittedRefusal::NoToken,
    )?;
    assert!(!fixture.path(".ea").exists());
    Ok(())
}

#[test]
fn committed_write_refused_for_a_seal_or_the_decisions_through_the_whole_file_write() -> TestResult
{
    let fixture = Fixture::with_committed_files()?;
    let before = fixture.ea_files()?;
    for rel in [".ea/state/MLS-0012.json", ".ea/state/decisions.jsonl"] {
        assert_refused(
            write_file(
                &fixture.repo,
                Path::new(rel),
                b"",
                Some(&CommittedWriter::import()),
            ),
            CommittedRefusal::OwnWriter,
        )?;
    }
    assert_eq!(fixture.ea_files()?, before);
    Ok(())
}

#[test]
fn committed_write_refused_for_a_path_in_neither_tier() -> TestResult {
    let fixture = Fixture::with_committed_files()?;
    let before = fixture.ea_files()?;
    let absolute = fixture.path(".ea/config.toml");
    for rel in [
        absolute.as_path(),
        Path::new(".ea/state/../config.toml"),
        Path::new(".ea/local/../config.toml"),
        Path::new(".ea/worktrees/abc-0001/README.md"),
        Path::new(".ea/state.json"),
        Path::new("README.md"),
        Path::new(""),
    ] {
        assert_refused(
            write_file(&fixture.repo, rel, b"x", Some(&CommittedWriter::init())),
            CommittedRefusal::Unclassified,
        )?;
    }
    assert_eq!(fixture.ea_files()?, before);
    assert!(!fixture.path("README.md").exists());
    Ok(())
}

#[test]
fn committed_write_refused_never_applies_to_the_local_tier() -> TestResult {
    let fixture = Fixture::new()?;
    let rel = Path::new(".ea/local/research/brief.md");
    write_file(&fixture.repo, rel, b"first\n", None)?;
    write_file(&fixture.repo, rel, b"second\n", None)?;
    assert_eq!(
        fs::read(fixture.path(".ea/local/research/brief.md"))?,
        b"second\n"
    );
    let folder = fixture.path(".ea/local/research");
    assert_eq!(fs::read_dir(folder)?.count(), 1, "a temporary file is left");
    Ok(())
}

#[test]
fn committed_write_refused_lifts_for_the_config_and_rules_with_every_token() -> TestResult {
    let fixture = Fixture::new()?;
    let tokens = [
        CommittedWriter::init(),
        CommittedWriter::config_set(),
        CommittedWriter::rules(),
        CommittedWriter::ship_open(),
        CommittedWriter::import(),
    ];
    for (index, token) in tokens.iter().enumerate() {
        let text = format!("written {index}\n");
        for rel in [".ea/config.toml", ".ea/rules.yaml"] {
            write_file(&fixture.repo, Path::new(rel), text.as_bytes(), Some(token))?;
            assert_eq!(fs::read_to_string(fixture.path(rel))?, text);
        }
    }
    Ok(())
}

#[test]
fn committed_seal_io_writes_the_pretty_form_once_named_after_its_milestone() -> TestResult {
    let fixture = Fixture::new()?;
    let path = write_seal(
        &fixture.repo,
        &seal("MLS-0012")?,
        &CommittedWriter::import(),
    )?;
    assert_eq!(path, fixture.repo.seal("MLS-0012"));
    let text = fs::read_to_string(&path)?;
    assert_eq!(text, SEAL_EXAMPLE);
    let task_lines = text
        .lines()
        .filter(|line| line.starts_with("  {\"key\": \"ABC-"))
        .count();
    assert_eq!(task_lines, 3, "one Task per line");
    assert_eq!(Seal::parse(&text).map_err(model)?, seal("MLS-0012")?);
    let names: Vec<_> = fs::read_dir(fixture.path(".ea/state"))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<_, _>>()?;
    assert_eq!(names, ["MLS-0012.json"], "a temporary file is left");
    Ok(())
}

#[test]
fn committed_seal_io_refuses_an_existing_seal_and_leaves_it_byte_identical() -> TestResult {
    let fixture = Fixture::new()?;
    write_seal(
        &fixture.repo,
        &seal("MLS-0012")?,
        &CommittedWriter::ship_open(),
    )?;
    let before = fixture.ea_files()?;
    let mut changed = seal("MLS-0012")?;
    changed.high.milestone = 13;
    assert_refused(
        write_seal(&fixture.repo, &changed, &CommittedWriter::ship_open()),
        CommittedRefusal::SealExists,
    )?;
    assert_refused(
        write_seal(&fixture.repo, &changed, &CommittedWriter::import()),
        CommittedRefusal::SealExists,
    )?;
    assert_eq!(fixture.ea_files()?, before);
    Ok(())
}

#[test]
fn committed_seal_io_one_reader_returns_seals_decisions_and_state_records() -> TestResult {
    let fixture = Fixture::new()?;
    let repo = &fixture.repo;
    let token = CommittedWriter::import();
    write_seal(repo, &seal("MLS-0012")?, &token)?;
    write_seal(repo, &seal("MLS-0011")?, &token)?;
    let rows = [
        decision("D1", "", Some(DecisionBy::LegacyOperator))?,
        decision("D17", "Ruled.", None)?,
    ];
    append_decisions(repo, &rows, &token)?;

    let project: ProjectCode = "ABC".parse().map_err(|e| encode(&e))?;
    let log = Log::open(repo, project, writer_info()?, |_| ())?;
    let writer = Writer::spawn(log, ())?;
    let task = TaskStatusSet {
        task: "ABC-0141".parse::<TaskKey>()?,
        status: TaskStatus::ALL[0],
        request: None,
    };
    let run = RunStatusSet {
        run: "RUN-00000001".parse::<RunKey>()?,
        status: RunStatus::ALL[0],
        request: None,
    };
    for body in [Body::TaskStatus(task.clone()), Body::RunStatus(run)] {
        writer
            .submit(NewRecord {
                actor: "test".to_owned(),
                body,
            })?
            .wait()?;
    }
    writer.stop();

    let Tiers {
        seals,
        decisions,
        state,
    } = read(repo)?;
    assert_eq!(seals, [seal("MLS-0011")?, seal("MLS-0012")?]);
    assert_eq!(decisions, rows);
    let bodies: Vec<_> = state
        .iter()
        .map(|record| match &record.payload {
            Payload::Inline(body) => Some(body.clone()),
            Payload::Blob { .. } => None,
        })
        .collect();
    assert_eq!(bodies.len(), 2, "the segment header and the Task status");
    assert!(matches!(bodies[0], Some(Body::SegmentOpen(_))));
    assert_eq!(bodies[1], Some(Body::TaskStatus(task)));
    Ok(())
}

#[test]
fn committed_seal_io_reader_of_an_empty_repository_returns_nothing() -> TestResult {
    let fixture = Fixture::new()?;
    let tiers = read(&fixture.repo)?;
    assert!(tiers.seals.is_empty() && tiers.decisions.is_empty() && tiers.state.is_empty());
    Ok(())
}

#[test]
fn committed_seal_io_reader_refuses_a_seal_named_after_another_milestone() -> TestResult {
    let fixture = Fixture::new()?;
    fs::create_dir_all(fixture.path(".ea/state"))?;
    fs::write(fixture.path(".ea/state/MLS-0013.json"), SEAL_EXAMPLE)?;
    assert!(matches!(read(&fixture.repo), Err(StoreError::Seal { .. })));
    Ok(())
}

#[test]
fn committed_seal_io_reader_refuses_a_decision_line_that_fails_its_model() -> TestResult {
    let fixture = Fixture::new()?;
    fs::create_dir_all(fixture.path(".ea/state"))?;
    let line = DECISION_EXAMPLE.replace("\"by\"", "\"format\": 2, \"by\"");
    fs::write(
        fixture.path(".ea/state/decisions.jsonl"),
        format!("{DECISION_EXAMPLE}\n{line}\n"),
    )?;
    let Err(error) = read(&fixture.repo) else {
        return Err("a Decision line with a format field was read".into());
    };
    assert!(
        matches!(&error, StoreError::Decision { line: 2, .. }),
        "{error:?}"
    );
    assert_eq!(error.code(), ErrorCode::SchemaValidationFailed);
    Ok(())
}

#[test]
fn committed_decision_rules_refuse_a_1001_character_ruling_with_exit_2() -> TestResult {
    let fixture = Fixture::with_committed_files()?;
    let before = fixture.ea_files()?;
    let long = decision("D17", &"r".repeat(1_001), None)?;
    for token in [CommittedWriter::import(), CommittedWriter::ship_open()] {
        assert_model_refusal(
            append_decisions(&fixture.repo, std::slice::from_ref(&long), &token),
            ErrorCode::RulingTooLong,
            "ruling_too_long: D17 1001 characters",
        )?;
    }
    assert_eq!(fixture.ea_files()?, before);
    let longest = decision("D18", &"r".repeat(1_000), None)?;
    append_decisions(
        &fixture.repo,
        std::slice::from_ref(&longest),
        &CommittedWriter::ship_open(),
    )?;
    assert_eq!(read(&fixture.repo)?.decisions.last(), Some(&longest));
    Ok(())
}

#[test]
fn committed_decision_rules_admit_an_empty_imported_ruling_by_bare_operator() -> TestResult {
    let fixture = Fixture::new()?;
    let row = decision("D17", "", Some(DecisionBy::LegacyOperator))?;
    append_decisions(
        &fixture.repo,
        std::slice::from_ref(&row),
        &CommittedWriter::import(),
    )?;
    let text = fs::read_to_string(fixture.repo.decisions())?;
    assert!(text.contains("\"ruling\": \"\"") && text.contains("\"by\": \"operator\""));
    assert_eq!(read(&fixture.repo)?.decisions, [row]);
    Ok(())
}

#[test]
fn committed_decision_rules_refuse_an_empty_ruling_from_ship_open() -> TestResult {
    let fixture = Fixture::new()?;
    for by in [None, Some(DecisionBy::LegacyOperator)] {
        assert_model_refusal(
            append_decisions(
                &fixture.repo,
                &[decision("D17", "", by)?],
                &CommittedWriter::ship_open(),
            ),
            ErrorCode::RulingEmpty,
            "ruling_empty: D17",
        )?;
    }
    assert!(!fixture.repo.decisions().exists());
    Ok(())
}

#[test]
fn committed_decision_rules_append_without_rewriting_existing_lines() -> TestResult {
    let fixture = Fixture::new()?;
    let token = CommittedWriter::ship_open();
    append_decisions(&fixture.repo, &[], &token)?;
    assert_eq!(fs::read(fixture.repo.decisions())?, b"");

    append_decisions(&fixture.repo, &[decision("D1", "First.", None)?], &token)?;
    let first = fs::read(fixture.repo.decisions())?;
    let more = [
        decision("D2", "Second.", None)?,
        decision("D3", "Third.", None)?,
    ];
    append_decisions(&fixture.repo, &more, &token)?;
    let after = fs::read(fixture.repo.decisions())?;
    assert!(after.starts_with(&first), "an existing line was rewritten");
    let added = String::from_utf8(after[first.len()..].to_vec())?;
    let expected: Vec<String> = more
        .iter()
        .map(|row| row.to_line(RowOrigin::Hub))
        .collect::<Result<_, _>>()
        .map_err(model)?;
    assert_eq!(added, format!("{}\n", expected.join("\n")));

    // A batch holding one refused row appends none of its rows.
    let batch = [decision("D4", "Fourth.", None)?, decision("D5", "", None)?];
    assert_model_refusal(
        append_decisions(&fixture.repo, &batch, &token),
        ErrorCode::RulingEmpty,
        "ruling_empty: D5",
    )?;
    assert_eq!(fs::read(fixture.repo.decisions())?, after);
    Ok(())
}

/// Every token, each with the verb its constructor names.
fn every_token() -> [(CommittedWriter, Verb); 5] {
    [
        (CommittedWriter::init(), Verb::Init),
        (CommittedWriter::config_set(), Verb::ConfigSet),
        (CommittedWriter::rules(), Verb::Rules),
        (CommittedWriter::ship_open(), Verb::ShipOpen),
        (CommittedWriter::import(), Verb::Import),
    ]
}

#[test]
fn committed_decision_origin_from_token() -> TestResult {
    let fixture = Fixture::new()?;
    append_decisions(
        &fixture.repo,
        &[decision("D16", "Ruled.", None)?],
        &CommittedWriter::ship_open(),
    )?;
    let before = fixture.ea_files()?;
    let empty = decision("D17", "", Some(DecisionBy::LegacyOperator))?;
    for token in [
        CommittedWriter::ship_open(),
        CommittedWriter::init(),
        CommittedWriter::config_set(),
        CommittedWriter::rules(),
    ] {
        assert_model_refusal(
            append_decisions(&fixture.repo, std::slice::from_ref(&empty), &token),
            ErrorCode::RulingEmpty,
            "ruling_empty: D17",
        )?;
        assert_eq!(fixture.ea_files()?, before, "{:?} wrote", token.verb());
    }
    let long = decision("D18", &"r".repeat(1_001), None)?;
    for (token, _) in every_token() {
        assert_model_refusal(
            append_decisions(&fixture.repo, std::slice::from_ref(&long), &token),
            ErrorCode::RulingTooLong,
            "ruling_too_long: D18 1001 characters",
        )?;
        assert_eq!(fixture.ea_files()?, before, "{:?} wrote", token.verb());
    }
    append_decisions(
        &fixture.repo,
        std::slice::from_ref(&empty),
        &CommittedWriter::import(),
    )?;
    assert_eq!(read(&fixture.repo)?.decisions.last(), Some(&empty));
    Ok(())
}

#[test]
fn committed_seal_token_verbs() -> TestResult {
    for (token, verb) in every_token() {
        assert_eq!(token.verb(), verb);
        // No wildcard arm: a sixth verb fails to compile here.
        let writes_seals = match verb {
            Verb::ShipOpen | Verb::Import => true,
            Verb::Init | Verb::ConfigSet | Verb::Rules => false,
        };
        let fixture = Fixture::with_committed_files()?;
        let before = fixture.ea_files()?;
        let result = write_seal(&fixture.repo, &seal("MLS-0013")?, &token);
        if writes_seals {
            assert_eq!(result?, fixture.repo.seal("MLS-0013"));
            assert_eq!(
                read(&fixture.repo)?.seals,
                [seal("MLS-0012")?, seal("MLS-0013")?]
            );
        } else {
            assert_refused(result, CommittedRefusal::WrongVerb)?;
            assert_eq!(fixture.ea_files()?, before, "{verb:?} wrote");
        }
    }
    Ok(())
}
