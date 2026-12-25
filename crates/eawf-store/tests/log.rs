//! The hash-chained log: the chain of `state.jsonl`, monthly `run`
//! segments chained across files, the record caps with the blob store, the
//! full chain check, and append then replay over generated records.

use std::cell::Cell;
use std::error::Error;
use std::fmt::Display;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_layout::{Class, Instance, Repo, RuntimeKind};
use eawf_model::keys::{CriterionKey, Digest, MilestoneKey, ProjectCode, RunKey, TaskKey};
use eawf_model::seal::Version;
use eawf_model::status::{Lifecycle, RunStatus, TaskStatus};
use eawf_store::error::{ChainDefect, StoreError};
use eawf_store::log::{
    ChainSummary, Clock, FORMAT_WRITE, Log, NewRecord, RUN_RECORD_CAP, STATE_BODY_CAP, verify_chain,
};
use eawf_store::record::{
    Body, CriterionEvidence, Kind, MilestoneSealed, Payload, Record, RunStatusSet, SegmentOpen,
    StreamName, TaskStatusSet, UtcMillis, WriterInfo,
};
use eawf_store::relpath::RelPath;
use proptest::prelude::*;
use proptest::sample::select;
use proptest::test_runner::TestRunner;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

/// A test that stops at the first fixture step that fails.
type TestResult = Result<(), Box<dyn Error>>;

/// 2027-01-14T09:12:40.118Z.
const JAN_14_MS: u64 = 1_799_917_960_118;
/// 2027-01-31T23:59:59.999Z, the last millisecond of January.
const JAN_END_MS: u64 = 1_801_439_999_999;
/// 2027-02-01T00:00:00.000Z.
const FEB_1_MS: u64 = 1_801_440_000_000;

const STATE_FILE: &str = "state.jsonl";
const JAN_FILE: &str = "run-2027-01.jsonl";
const FEB_FILE: &str = "run-2027-02.jsonl";

/// A clock the test moves by hand; the log holds a clone.
#[derive(Debug, Clone)]
struct FakeClock(Rc<Cell<SystemTime>>);

impl FakeClock {
    fn at_millis(millis: u64) -> Self {
        Self(Rc::new(Cell::new(time(millis))))
    }

    fn set_millis(&self, millis: u64) {
        self.0.set(time(millis));
    }

    fn set(&self, at: SystemTime) {
        self.0.set(at);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> SystemTime {
        self.0.get()
    }
}

fn time(millis: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(millis)
}

/// A managed repository in a temporary folder and the clock its log reads.
struct Fixture {
    _dir: TempDir,
    repo: Repo,
    clock: FakeClock,
}

impl Fixture {
    fn new(millis: u64) -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let repo = Repo {
            main_root: dir.path().to_path_buf(),
            class: Class::Managed,
        };
        Ok(Self {
            _dir: dir,
            repo,
            clock: FakeClock::at_millis(millis),
        })
    }

    fn log(&self) -> Result<Log<FakeClock>, StoreError> {
        Log::with_clock(
            &self.repo,
            project()?,
            writer()?,
            self.clock.clone(),
            |_| (),
        )
    }

    fn path(&self, file: &str) -> Result<PathBuf, Box<dyn Error>> {
        Ok(self.repo.runtime(RuntimeKind::Log)?.join(file))
    }

    /// The lines of a segment file, newlines removed.
    fn lines(&self, file: &str) -> Result<Vec<String>, Box<dyn Error>> {
        let text = fs::read_to_string(self.path(file)?)?;
        Ok(text.lines().map(str::to_owned).collect())
    }

    fn write_lines(&self, file: &str, lines: &[String]) -> TestResult {
        let mut text = lines.join("\n");
        text.push('\n');
        fs::write(self.path(file)?, text)?;
        Ok(())
    }

    /// The `run-*.jsonl` file names, oldest first.
    fn run_files(&self) -> Result<Vec<String>, Box<dyn Error>> {
        let mut names = Vec::new();
        for entry in fs::read_dir(self.repo.runtime(RuntimeKind::Log)?)? {
            let name = entry?.file_name().to_string_lossy().into_owned();
            if name.starts_with("run-") {
                names.push(name);
            }
        }
        names.sort();
        Ok(names)
    }
}

fn project() -> Result<ProjectCode, StoreError> {
    "ABC".parse().map_err(|e| encode(&e))
}

fn writer() -> Result<WriterInfo, StoreError> {
    Ok(WriterInfo {
        version: "0.1.0-dev.1".parse::<Version>().map_err(|e| encode(&e))?,
        instance: Instance::parse("default").map_err(|e| encode(&e))?,
    })
}

fn encode(error: &impl Display) -> StoreError {
    StoreError::Encode {
        kind: "fixture",
        reason: error.to_string(),
    }
}

fn task(number: u32, actor: &str) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: actor.to_owned(),
        body: Body::TaskStatus(TaskStatusSet {
            task: format!("ABC-{number:04}").parse::<TaskKey>()?,
            status: TaskStatus::ALL[number as usize % TaskStatus::ALL.len()],
            request: None,
        }),
    })
}

fn run(number: u32, actor: &str) -> Result<NewRecord, Box<dyn Error>> {
    Ok(NewRecord {
        actor: actor.to_owned(),
        body: Body::RunStatus(RunStatusSet::moved(
            format!("RUN-{number:08}").parse::<RunKey>()?,
            RunStatus::ALL[number as usize % RunStatus::ALL.len()],
            None,
        )),
    })
}

fn evidence(path: String) -> Result<Body, Box<dyn Error>> {
    Ok(Body::CriterionEvidence(CriterionEvidence {
        task: "ABC-0141".parse::<TaskKey>()?,
        criterion: "c1".parse::<CriterionKey>()?,
        path: RelPath::try_from(path)?,
        sha256: format!("sha256:{}", "9f".repeat(32)).parse::<Digest>()?,
    }))
}

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn digest_of(line: &str) -> String {
    format!("sha256:{}", hex(line.as_bytes()))
}

fn segment_open(record: &Record) -> Option<&SegmentOpen> {
    if let Payload::Inline(Body::SegmentOpen(open)) = &record.payload {
        Some(open)
    } else {
        None
    }
}

fn parse_all(lines: &[String]) -> Result<Vec<Record>, StoreError> {
    lines.iter().map(|line| Record::parse_line(line)).collect()
}

/// Asserts `lines` run on from `seq` and `prev` without a gap, each `prev`
/// the digest of the line before it.
fn assert_chained(lines: &[String], seq: u64, prev: Option<String>) -> TestResult {
    let mut expected = (seq, prev);
    for line in lines {
        let record = Record::parse_line(line)?;
        assert_eq!(record.seq, expected.0, "{line}");
        assert_eq!(
            record.prev.as_ref().map(Digest::as_str),
            expected.1.as_deref(),
            "{line}"
        );
        expected = (record.seq + 1, Some(digest_of(line)));
    }
    Ok(())
}

/// Asserts `result` is a chain refusal of `file`, `segment` and `seq`.
fn assert_chain_error(
    result: Result<ChainSummary, StoreError>,
    file: &str,
    segment: Option<&str>,
    seq: Option<u64>,
    defect: &ChainDefect,
) {
    let expected = StoreError::Chain {
        file: file.to_owned(),
        segment: segment.map(str::to_owned),
        seq,
        defect: defect.clone(),
    };
    assert_eq!(result, Err(expected));
}

/// A state stream of a header and `count` `task.status` lines.
fn state_log(fixture: &Fixture, count: u32) -> TestResult {
    let mut log = fixture.log()?;
    for number in 0..count {
        log.append(task(number, "agent")?)?;
    }
    Ok(())
}

/// A run stream of two January records and two February records.
fn two_month_run_log(fixture: &Fixture) -> TestResult {
    let mut log = fixture.log()?;
    fixture.clock.set_millis(JAN_END_MS - 1);
    log.append(run(1, "hub")?)?;
    fixture.clock.set_millis(JAN_END_MS);
    log.append(run(2, "hub")?)?;
    fixture.clock.set_millis(FEB_1_MS);
    log.append(run(3, "hub")?)?;
    log.append(run(4, "hub")?)?;
    Ok(())
}

// The hash chain of `state.jsonl`.

#[test]
fn log_hash_chain_new_state_stream_opens_at_seq_0_and_chains_every_line() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    let mut log = fixture.log()?;
    let mut written = Vec::new();
    for number in 0..4 {
        written.push(log.append(task(number, "agent")?)?);
    }
    let bytes = fs::read(fixture.path(STATE_FILE)?)?;
    let text = String::from_utf8(bytes)?;
    assert!(text.ends_with('\n'));
    let lines = fixture.lines(STATE_FILE)?;
    assert_eq!(lines.len(), 5);
    assert_eq!(text.matches('\n').count(), lines.len());
    for line in &lines {
        assert!(serde_json::from_str::<Value>(line)?.is_object(), "{line}");
    }
    let records = parse_all(&lines)?;
    assert_eq!(records[0].seq, 0);
    assert_eq!(records[0].prev, None);
    assert_eq!(records[0].actor, "hub");
    assert_eq!(
        segment_open(&records[0]),
        Some(&SegmentOpen {
            stream: StreamName::State,
            segment: "1".to_owned(),
            prev_segment_head: None,
            format: FORMAT_WRITE,
            writer: writer()?,
        })
    );
    assert_chained(&lines, 0, None)?;
    assert_eq!(records[1..], written[..]);
    Ok(())
}

#[test]
fn log_hash_chain_reopened_log_extends_the_chain_without_a_new_header() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    state_log(&fixture, 2)?;
    let appended = fixture.log()?.append(task(7, "agent")?)?;
    let lines = fixture.lines(STATE_FILE)?;
    assert_eq!(lines.len(), 4);
    assert_chained(&lines, 0, None)?;
    assert_eq!(appended.seq, 3);
    let headers = parse_all(&lines)?
        .iter()
        .filter(|record| segment_open(record).is_some())
        .count();
    assert_eq!(headers, 1);
    Ok(())
}

#[test]
fn log_hash_chain_stamps_at_in_utc_milliseconds() -> TestResult {
    let fixture = Fixture::new(0)?;
    let mut log = fixture.log()?;
    let cases = [
        (0, "1970-01-01T00:00:00.000Z"),
        (JAN_14_MS, "2027-01-14T09:12:40.118Z"),
        (1_835_481_599_999, "2028-02-29T23:59:59.999Z"),
        (253_402_300_799_999, "9999-12-31T23:59:59.999Z"),
    ];
    for (millis, at) in cases {
        fixture.clock.set_millis(millis);
        let record = log.append(task(1, "agent")?)?;
        assert_eq!(record.at.as_str(), at);
    }
    Ok(())
}

#[test]
fn log_hash_chain_refuses_a_clock_out_of_range_and_appends_nothing() -> TestResult {
    let fixture = Fixture::new(0)?;
    let mut log = fixture.log()?;
    let too_late = time(253_402_300_800_000);
    let too_early = UNIX_EPOCH
        .checked_sub(Duration::from_millis(1))
        .ok_or("no time before 1970")?;
    for at in [too_late, too_early] {
        fixture.clock.set(at);
        let refused = log.append(task(1, "agent")?);
        assert!(
            matches!(refused, Err(StoreError::Clock { .. })),
            "{refused:?}"
        );
    }
    assert!(!fixture.path(STATE_FILE)?.exists());
    Ok(())
}

#[test]
fn log_hash_chain_refuses_a_caller_segment_open() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    let mut log = fixture.log()?;
    let header = Body::SegmentOpen(SegmentOpen {
        stream: StreamName::State,
        segment: "1".to_owned(),
        prev_segment_head: None,
        format: FORMAT_WRITE,
        writer: writer()?,
    });
    let refused = log.append(NewRecord {
        actor: "agent".to_owned(),
        body: header,
    });
    assert_eq!(
        refused,
        Err(StoreError::ReservedKind {
            kind: Kind::SegmentOpen
        })
    );
    assert!(!fixture.path(STATE_FILE)?.exists());
    Ok(())
}

#[test]
fn log_hash_chain_open_cuts_a_last_line_without_newline() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    state_log(&fixture, 2)?;
    let path = fixture.path(STATE_FILE)?;
    let mut bytes = fs::read(&path)?;
    let last = fixture.lines(STATE_FILE)?.pop().ok_or("no last line")?;
    let kept = bytes.len() - last.len() - 1;
    bytes.pop();
    fs::write(&path, &bytes)?;
    fixture.log()?;
    assert_eq!(fs::read(&path)?, bytes[..kept]);
    Ok(())
}

#[test]
fn log_hash_chain_open_finds_the_last_line_past_one_read_step() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    let mut log = fixture.log()?;
    log.append(NewRecord {
        actor: "agent".to_owned(),
        body: evidence("a".repeat(20_000))?,
    })?;
    log.append(NewRecord {
        actor: "agent".to_owned(),
        body: evidence("b".repeat(30_000))?,
    })?;
    drop(log);
    let appended = fixture.log()?.append(task(3, "agent")?)?;
    assert_eq!(appended.seq, 3);
    assert_chained(&fixture.lines(STATE_FILE)?, 0, None)?;
    Ok(())
}

// Monthly `run` segments.

#[test]
fn log_run_segments_chain_across_two_months_and_fail_on_an_edited_link() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    two_month_run_log(&fixture)?;
    assert_eq!(fixture.run_files()?, [JAN_FILE, FEB_FILE]);
    let january = fixture.lines(JAN_FILE)?;
    let february = fixture.lines(FEB_FILE)?;
    assert_eq!((january.len(), february.len()), (3, 3));
    assert_chained(&january, 0, None)?;
    let january_head = digest_of(&january[2]);
    assert_chained(&february, 3, Some(january_head.clone()))?;
    let first = Record::parse_line(&february[0])?;
    let open = segment_open(&first).ok_or("February opens with segment.open")?;
    assert_eq!(open.segment, "2027-02");
    assert_eq!(open.stream, StreamName::Run);
    assert_eq!(
        first.prev.as_ref().map(Digest::as_str),
        Some(january_head.as_str())
    );
    assert_eq!(open.prev_segment_head, first.prev);
    assert_eq!(
        verify_chain(&fixture.repo),
        Ok(ChainSummary {
            state_lines: 0,
            run_lines: 6
        })
    );

    let mut edited = february.clone();
    edited[0] = edited[0].replacen(&january_head, &format!("sha256:{}", "0".repeat(64)), 1);
    assert_ne!(edited[0], february[0]);
    assert_eq!(Record::parse_line(&edited[0])?.seq, 3);
    fixture.write_lines(FEB_FILE, &edited)?;
    assert_chain_error(
        verify_chain(&fixture.repo),
        FEB_FILE,
        Some("2027-02"),
        Some(3),
        &ChainDefect::Prev,
    );
    Ok(())
}

#[test]
fn log_run_segments_reopen_and_a_clock_step_back_extend_the_latest_month() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    two_month_run_log(&fixture)?;
    let mut log = fixture.log()?;
    let after_reopen = log.append(run(5, "hub")?)?;
    fixture.clock.set_millis(JAN_14_MS);
    let stepped_back = log.append(run(6, "hub")?)?;
    assert_eq!((after_reopen.seq, stepped_back.seq), (6, 7));
    assert_eq!(stepped_back.at.as_str(), "2027-01-14T09:12:40.118Z");
    assert_eq!(fixture.run_files()?, [JAN_FILE, FEB_FILE]);
    assert_eq!(fixture.lines(FEB_FILE)?.len(), 5);
    assert_eq!(
        verify_chain(&fixture.repo)?,
        ChainSummary {
            state_lines: 0,
            run_lines: 8
        }
    );
    Ok(())
}

#[test]
fn log_run_segments_keep_their_own_seq_apart_from_state() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    let mut log = fixture.log()?;
    let first_state = log.append(task(1, "agent")?)?;
    let first_run = log.append(run(1, "hub")?)?;
    let second_state = log.append(task(2, "agent")?)?;
    assert_eq!(
        (first_state.seq, first_run.seq, second_state.seq),
        (1, 1, 2)
    );
    assert_eq!(
        verify_chain(&fixture.repo)?,
        ChainSummary {
            state_lines: 3,
            run_lines: 2
        }
    );
    Ok(())
}

// Record caps.

#[test]
fn log_record_caps_refuse_a_run_record_of_4097_bytes_and_append_one_of_4096() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    let mut log = fixture.log()?;
    log.append(run(1, "hub")?)?;
    let before = fs::read(fixture.path(JAN_FILE)?)?;
    let lines = fixture.lines(JAN_FILE)?;
    let base = Record {
        seq: 2,
        prev: Some(digest_of(&lines[1]).parse()?),
        at: UtcMillis::try_from("2027-01-14T09:12:40.118Z".to_owned())?,
        actor: String::new(),
        repo: project()?,
        payload: Payload::Inline(run(2, "")?.body),
    }
    .to_line()?
    .len();
    let pad = RUN_RECORD_CAP - base;

    let refused = log.append(run(2, &"a".repeat(pad + 1))?);
    assert_eq!(
        refused,
        Err(StoreError::RecordTooLarge {
            kind: Kind::RunStatus,
            bytes: 4_097,
            cap: 4_096
        })
    );
    assert_eq!(fs::read(fixture.path(JAN_FILE)?)?, before);

    let appended = log.append(run(2, &"a".repeat(pad))?)?;
    assert_eq!(appended.seq, 2);
    let lines = fixture.lines(JAN_FILE)?;
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[2].len(), 4_096);
    assert_eq!(appended.to_line()?, lines[2]);
    assert!(verify_chain(&fixture.repo).is_ok());
    Ok(())
}

#[test]
fn log_record_caps_move_a_state_body_over_262144_bytes_to_a_blob() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    let mut log = fixture.log()?;
    let overhead = serde_json::to_vec(&evidence("a".to_owned())?)?.len() - 1;

    let at_cap = evidence("a".repeat(STATE_BODY_CAP - overhead))?;
    assert_eq!(serde_json::to_vec(&at_cap)?.len(), 262_144);
    let inline = log.append(NewRecord {
        actor: "agent".to_owned(),
        body: at_cap.clone(),
    })?;
    assert_eq!(inline.payload, Payload::Inline(at_cap));

    let over = evidence("b".repeat(STATE_BODY_CAP + 1 - overhead))?;
    let body = serde_json::to_vec(&over)?;
    assert_eq!(body.len(), 262_145);
    let moved = log.append(NewRecord {
        actor: "agent".to_owned(),
        body: over,
    })?;
    let Payload::Blob { kind, blob } = &moved.payload else {
        return Err("the body over the cap stays inline".into());
    };
    assert_eq!(*kind, Kind::CriterionEvidence);
    assert_eq!(blob.bytes, 262_145);
    let digest = hex(&body);
    assert_eq!(blob.blob.as_str(), format!("sha256:{digest}"));

    let line = fixture.lines(STATE_FILE)?.pop().ok_or("no last line")?;
    let data = &serde_json::from_str::<Value>(&line)?["data"];
    assert_eq!(
        *data,
        json!({"blob": format!("sha256:{digest}"), "bytes": 262_145})
    );
    let blob_path = fixture
        .repo
        .runtime(RuntimeKind::Blobs)?
        .join(&digest[..2])
        .join(&digest);
    let stored = fs::read(&blob_path)?;
    assert_eq!(hex(&stored), digest);
    assert_eq!(stored, body);
    assert!(verify_chain(&fixture.repo).is_ok());
    Ok(())
}

// The full chain check.

#[test]
fn log_chain_verify_passes_an_absent_log_with_no_lines() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    assert_eq!(
        verify_chain(&fixture.repo)?,
        ChainSummary {
            state_lines: 0,
            run_lines: 0
        }
    );
    Ok(())
}

#[test]
fn log_chain_verify_reads_every_line_of_both_streams_of_a_clean_log() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    state_log(&fixture, 5)?;
    two_month_run_log(&fixture)?;
    let run_lines = fixture.lines(JAN_FILE)?.len() + fixture.lines(FEB_FILE)?.len();
    assert_eq!(
        verify_chain(&fixture.repo)?,
        ChainSummary {
            state_lines: fixture.lines(STATE_FILE)?.len() as u64,
            run_lines: run_lines as u64,
        }
    );
    Ok(())
}

#[test]
fn log_chain_verify_names_the_segment_and_seq_after_one_edited_byte() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    state_log(&fixture, 5)?;
    let mut lines = fixture.lines(STATE_FILE)?;
    assert_eq!(lines.len(), 6);
    let edited = lines[2].replacen("\"agent\"", "\"agenT\"", 1);
    assert_eq!(edited.len(), lines[2].len());
    assert_ne!(edited, lines[2]);
    lines[2] = edited;
    fixture.write_lines(STATE_FILE, &lines)?;
    assert_chain_error(
        verify_chain(&fixture.repo),
        STATE_FILE,
        Some("1"),
        Some(3),
        &ChainDefect::Prev,
    );
    Ok(())
}

#[test]
fn log_chain_verify_names_a_seq_gap() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    state_log(&fixture, 4)?;
    let mut lines = fixture.lines(STATE_FILE)?;
    lines.remove(2);
    fixture.write_lines(STATE_FILE, &lines)?;
    assert_chain_error(
        verify_chain(&fixture.repo),
        STATE_FILE,
        Some("1"),
        Some(3),
        &ChainDefect::SeqGap { expected: 2 },
    );
    Ok(())
}

#[test]
fn log_chain_verify_refuses_a_file_without_its_header() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    state_log(&fixture, 2)?;
    let mut lines = fixture.lines(STATE_FILE)?;
    lines.remove(0);
    fixture.write_lines(STATE_FILE, &lines)?;
    assert_chain_error(
        verify_chain(&fixture.repo),
        STATE_FILE,
        None,
        Some(1),
        &ChainDefect::NoSegmentOpen,
    );
    Ok(())
}

#[test]
fn log_chain_verify_refuses_a_record_of_the_other_stream() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    state_log(&fixture, 1)?;
    fixture.log()?.append(run(1, "hub")?)?;
    let mut lines = fixture.lines(STATE_FILE)?;
    lines.push(fixture.lines(JAN_FILE)?[1].clone());
    fixture.write_lines(STATE_FILE, &lines)?;
    assert_chain_error(
        verify_chain(&fixture.repo),
        STATE_FILE,
        Some("1"),
        Some(1),
        &ChainDefect::WrongStream(Kind::RunStatus),
    );
    Ok(())
}

#[test]
fn log_chain_verify_refuses_an_edited_segment_head() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    two_month_run_log(&fixture)?;
    let mut february = fixture.lines(FEB_FILE)?;
    let head = Record::parse_line(&february[0])?
        .prev
        .ok_or("February's header has a prev")?;
    let marker = format!("\"prev_segment_head\":\"{head}\"");
    let other = format!("\"prev_segment_head\":\"sha256:{}\"", "1".repeat(64));
    february[0] = february[0].replacen(&marker, &other, 1);
    fixture.write_lines(FEB_FILE, &february)?;
    assert_chain_error(
        verify_chain(&fixture.repo),
        FEB_FILE,
        Some("2027-02"),
        Some(3),
        &ChainDefect::SegmentHead,
    );
    Ok(())
}

#[test]
fn log_chain_verify_refuses_a_run_file_named_after_another_month() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    two_month_run_log(&fixture)?;
    fs::rename(fixture.path(FEB_FILE)?, fixture.path("run-2027-03.jsonl")?)?;
    assert_chain_error(
        verify_chain(&fixture.repo),
        "run-2027-03.jsonl",
        Some("2027-02"),
        Some(3),
        &ChainDefect::SegmentName {
            found: "2027-02".to_owned(),
        },
    );
    Ok(())
}

#[test]
fn log_chain_verify_refuses_an_unreadable_line() -> TestResult {
    let fixture = Fixture::new(JAN_14_MS)?;
    state_log(&fixture, 2)?;
    let path = fixture.path(STATE_FILE)?;
    let clean = fs::read(&path)?;
    let mut garbled = clean;
    garbled.extend_from_slice(b"{\"seq\":3}\n");
    fs::write(&path, &garbled)?;
    let refused = verify_chain(&fixture.repo);
    assert!(
        matches!(
            &refused,
            Err(StoreError::Chain {
                seq: Some(3),
                defect: ChainDefect::Unreadable(_),
                ..
            })
        ),
        "{refused:?}"
    );
    Ok(())
}

// Append then replay.

#[derive(Debug, Clone)]
struct Step {
    record: NewRecord,
    /// Milliseconds the clock moves before the append.
    advance: u64,
}

fn key<T>(pattern: &'static str) -> impl Strategy<Value = T> + Clone
where
    T: std::str::FromStr + std::fmt::Debug,
    T::Err: std::fmt::Debug,
{
    pattern.prop_filter_map("matches the key grammar", |text| text.parse::<T>().ok())
}

fn body_strategy() -> impl Strategy<Value = Body> {
    let digest = || key::<Digest>("sha256:[0-9a-f]{64}");
    prop_oneof![
        (
            key::<TaskKey>("ABC-[0-9]{4}"),
            select(TaskStatus::ALL.to_vec())
        )
            .prop_map(|(task, status)| Body::TaskStatus(TaskStatusSet {
                task,
                status,
                request: None
            })),
        (key::<MilestoneKey>("MLS-[0-9]{4}"), digest(), any::<u64>()).prop_map(
            |(milestone, seal_sha256, log_seq)| Body::MilestoneSealed(MilestoneSealed {
                milestone,
                seal_sha256,
                log_seq,
            })
        ),
        (
            key::<TaskKey>("ABC-[0-9]{4}"),
            key::<CriterionKey>("c[1-9][0-9]{0,2}"),
            "[a-z0-9_.]{1,8}(/[a-z0-9_.]{1,8}){0,3}"
                .prop_filter_map("is a repository-relative path", |text| {
                    RelPath::try_from(text).ok()
                }),
            digest(),
        )
            .prop_map(|(task, criterion, path, sha256)| {
                Body::CriterionEvidence(CriterionEvidence {
                    task,
                    criterion,
                    path,
                    sha256,
                })
            }),
        (
            key::<RunKey>("RUN-[0-9]{8}"),
            select(RunStatus::ALL.to_vec())
        )
            .prop_map(|(run, status)| Body::RunStatus(RunStatusSet::moved(run, status, None))),
    ]
}

/// Up to 40 days per step, so a sequence crosses month boundaries.
fn step_strategy() -> impl Strategy<Value = Step> {
    ("\\PC{0,16}", body_strategy(), 0_u64..3_456_000_000).prop_map(|(actor, body, advance)| Step {
        record: NewRecord { actor, body },
        advance,
    })
}

fn fail(error: impl Display) -> TestCaseError {
    TestCaseError::fail(error.to_string())
}

/// The records of `files` in order, `segment.open` lines left out.
fn replay(fixture: &Fixture, files: &[String]) -> Result<Vec<Record>, TestCaseError> {
    let mut records = Vec::new();
    for file in files {
        for record in parse_all(&fixture.lines(file).map_err(fail)?).map_err(fail)? {
            if segment_open(&record).is_none() {
                records.push(record);
            }
        }
    }
    Ok(records)
}

fn append_then_replay(steps: Vec<Step>) -> Result<(), TestCaseError> {
    let fixture = Fixture::new(JAN_14_MS).map_err(fail)?;
    let mut log = fixture.log().map_err(fail)?;
    let mut millis = JAN_14_MS;
    let (mut state, mut run) = (Vec::new(), Vec::new());
    for step in steps {
        millis += step.advance;
        fixture.clock.set_millis(millis);
        let written = log.append(step.record.clone()).map_err(fail)?;
        prop_assert_eq!(&written.actor, &step.record.actor);
        prop_assert_eq!(&written.payload, &Payload::Inline(step.record.body.clone()));
        match step.record.body.kind().stream() {
            Some(StreamName::State) => state.push(written),
            Some(StreamName::Run) => run.push(written),
            None => return Err(fail("a generated body is a segment.open")),
        }
    }
    let state_files = if fixture.path(STATE_FILE).map_err(fail)?.exists() {
        vec![STATE_FILE.to_owned()]
    } else {
        Vec::new()
    };
    let replayed_state = replay(&fixture, &state_files)?;
    let replayed_run = replay(&fixture, &fixture.run_files().map_err(fail)?)?;
    prop_assert_eq!(&replayed_state, &state);
    prop_assert_eq!(&replayed_run, &run);
    for records in [&replayed_state, &replayed_run] {
        prop_assert!(records.windows(2).all(|pair| pair[0].seq < pair[1].seq));
    }
    prop_assert!(verify_chain(&fixture.repo).is_ok());
    Ok(())
}

// Every append syncs its file and every new segment its folder, so a case
// costs disk syncs, not CPU: 64 cases of up to 11 steps still cross months
// and mix both streams, and stay far inside the runner's time limit on a
// disk with slow syncs. `proptest!` would put PROPTEST_CASES, which the
// nightly run sets to 10000, in place of the 64, so the test drives the
// runner itself.
#[test]
fn log_append_replay_prop() -> TestResult {
    let mut runner = TestRunner::new(ProptestConfig {
        source_file: Some(file!()),
        ..ProptestConfig::with_cases(64)
    });
    let steps = prop::collection::vec(step_strategy(), 0..12);
    runner.run(&steps, append_then_replay)?;
    Ok(())
}
