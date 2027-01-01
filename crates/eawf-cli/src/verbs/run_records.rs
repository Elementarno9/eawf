//! What the repository's log holds about one Run, read without the hub:
//! the report it ended with, and its activity (tokens, budget crossings,
//! stalls, errors, gates and jail decisions) with the text form of it.

use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::Path;

use eawf_layout::{Repo, RuntimeKind, evidence_file_name};
use eawf_model::keys::{Digest, RunKey, TaskKey};
use eawf_model::rows::{BlobRef, ObjectId};
use eawf_model::worker::AgentReport;
use eawf_store::blob;
use eawf_store::error::StoreError;
use eawf_store::log::{replay_runs, replay_state, sha256_hex};
use eawf_store::record::{
    BatchStepDone, Body, BudgetCrossing, BudgetLevel, GatedRef, Kind, Payload, RunError, RunReport,
    RunStall, SandboxDecision, SandboxVerdict, Usage, UsageQuality, UtcMillis,
};
use eawf_store::relpath::RelPath;
use serde::Serialize;

use crate::hub_call::plain;

/// The most lines of denials the text prints.
const DENIAL_LINES: usize = 20;

/// The code of the `run.error` records that hold a worker's error output,
/// which the Run's own facts already print.
const ERROR_OUTPUT_CODE: &str = "worker_error_output";

/// The code of the `run.error` records that say why no result of the gates is
/// recorded.
const GATES_NOT_RUN_CODE: &str = "gates_not_run";

/// Returns the last report `run` ended with in the state log of `repo`, or
/// `None` when the log holds none.
///
/// # Errors
///
/// Returns the store's refusal of a log or blob that cannot be read, and
/// [`StoreError::Record`] for a blob that is no `run.report` body.
pub fn report(repo: &Repo, run: &RunKey) -> Result<Option<AgentReport>, StoreError> {
    let mut reports = Vec::new();
    replay_state(
        &repo.runtime_path(RuntimeKind::Log),
        |record| match record.payload {
            Payload::Inline(Body::RunReport(body)) => reports.push(Stored::Inline(body)),
            Payload::Blob {
                kind: Kind::RunReport,
                blob,
            } => reports.push(Stored::Blob(blob)),
            Payload::Inline(_) | Payload::Blob { .. } => {}
        },
    )?;
    let blobs = repo.runtime_path(RuntimeKind::Blobs);
    // The last report of the Run wins, so the newest is read first.
    for stored in reports.into_iter().rev() {
        let body = stored.read(&blobs)?;
        if body.run == *run {
            return Ok(Some(body.report));
        }
    }
    Ok(None)
}

/// A `run.report` record of the state log: its body, or the blob the log
/// moved a large body to.
enum Stored {
    Inline(Box<RunReport>),
    Blob(BlobRef),
}

impl Stored {
    /// Returns the record's body, read from the blobs folder `blobs` when
    /// the log moved it there.
    ///
    /// # Errors
    ///
    /// Returns the store's refusal of a blob that cannot be read, and
    /// [`StoreError::Record`] for a blob that is no `run.report` body.
    fn read(self, blobs: &Path) -> Result<RunReport, StoreError> {
        match self {
            Self::Inline(body) => Ok(*body),
            Self::Blob(blob) => {
                serde_json::from_slice(&blob::read(blobs, &blob)?).map_err(|error| {
                    StoreError::Record {
                        seq: None,
                        field: None,
                        reason: format!("the run.report blob {}: {error}", blob.blob.as_str()),
                    }
                })
            }
        }
    }
}

/// One record of the Run with the time the log gave it.
#[derive(Debug, Serialize)]
pub struct Row<T> {
    /// When the record was written.
    pub at: UtcMillis,
    /// The record.
    pub record: T,
}

/// What the log holds about the work of one Run, each list oldest first.
#[derive(Debug, Default, Serialize)]
pub struct Activity {
    /// The tokens the Run spent; `None` when no record counts any.
    pub usage: Option<UsageTotals>,
    /// The crossings of the hub's budget written on this Run. Each counts the
    /// in-flight tokens of all live Runs, not the Run's own.
    pub budget: Vec<Row<BudgetCrossing>>,
    /// Its stalls.
    pub stalls: Vec<Stall>,
    /// The errors it met.
    pub errors: Vec<Row<RunError>>,
    /// The last result of its gates; `None` when the log holds none.
    pub gates: Option<Gates>,
    /// The jail's decisions about its requests.
    pub decisions: Vec<Row<SandboxDecision>>,
}

/// The tokens of a Run, summed over its usage records.
#[derive(Debug, Default, Serialize)]
pub struct UsageTotals {
    /// Input tokens neither read from nor written to the prompt cache.
    pub input_tokens: u64,
    /// Output tokens without the reasoning tokens counted apart.
    pub output_tokens: u64,
    /// Tokens read from the prompt cache.
    pub cache_read_tokens: u64,
    /// Tokens written to the prompt cache, of every lifetime.
    pub cache_write_tokens: u64,
    /// Reasoning tokens the provider counts apart.
    pub reasoning_tokens: u64,
    /// The sum of every kind, the number the hub holds against the budget.
    pub total_tokens: u64,
    /// The turns the records count.
    pub turns: usize,
    /// Whether any record is an estimate.
    pub estimated: bool,
    /// The records themselves.
    pub rows: Vec<Row<Usage>>,
}

/// One silence of a Run's worker. The log holds neither its end nor its full
/// length, only what the hub measured while it lasted.
#[derive(Debug, Serialize)]
pub struct Stall {
    /// When the silence began.
    pub started_at: UtcMillis,
    /// When the hub last measured it.
    pub measured_at: UtcMillis,
    /// Its length then, in milliseconds.
    pub gap_ms: u64,
    /// Whether a later record shows the worker heard again or the Run moved
    /// on.
    pub over: bool,
}

/// The last result of a Run's gates. The hub can run them again on the same
/// commit, and a later result takes the place of the one before it.
#[derive(Debug, Serialize)]
pub struct Gates {
    /// When the record of the result was written.
    pub at: UtcMillis,
    /// The commit they ran on; `None` when the record names none.
    pub commit: Option<ObjectId>,
    /// How they ended together.
    pub result: GatesResult,
    /// The gates the Task declared when they ran, in declared order; empty when
    /// it declared none, and when the log does not say how each one ended.
    pub rows: Vec<Gate>,
}

/// How the gates of a Run ended together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum GatesResult {
    /// Every gate passed, also when the Task declares none.
    Passed,
    /// At least one gate failed.
    Failed,
    /// No result is recorded: the gates did not all run, or the hub could not
    /// keep what they gave. One of them can have failed.
    NotRun,
}

/// One gate of a Run.
#[derive(Debug, Serialize)]
pub struct Gate {
    /// Its id in the Task.
    pub id: String,
    /// Whether it passed.
    pub passed: bool,
    /// The file that holds what it printed; `None` when the log cites none,
    /// as for a gate no criterion names.
    pub evidence: Option<Evidence>,
}

/// An evidence file as the log cites it.
#[derive(Debug, Clone, Serialize)]
pub struct Evidence {
    /// Its path in the repository.
    pub path: RelPath,
    /// Its digest.
    pub sha256: Digest,
}

/// Returns the activity of the Run `run` from the log of `repo`, up to
/// the last record written; a Run the log does not name has none. `run` is
/// compared as text, so a word that is no Run key matches nothing.
///
/// # Errors
///
/// Returns the store's refusal of a log that cannot be read.
pub fn activity(repo: &Repo, run: &str) -> Result<Activity, StoreError> {
    let mut activity = Activity::default();
    let mut usage = Vec::new();
    // The last stall, until a record shows that it is over.
    let mut open: Option<RunStall> = None;
    let mut ended = None;
    replay_runs(&repo.runtime_path(RuntimeKind::Log), |record| {
        let at = record.at;
        let heard = match record.payload {
            Payload::Inline(Body::Usage(record)) if record.run.as_str() == run => {
                usage.push(Row { at, record });
                true
            }
            Payload::Inline(Body::BudgetCrossing(record)) if record.run.as_str() == run => {
                activity.budget.push(Row { at, record });
                false
            }
            Payload::Inline(Body::BatchStep(step))
                if step.run.as_ref().is_some_and(|of| of.as_str() == run) =>
            {
                if let (BatchStepDone::Gated(gated), Some(task)) = (step.step, step.task) {
                    ended = Some((at, Some((task, gated))));
                }
                false
            }
            Payload::Inline(Body::RunError(record)) if record.run.as_str() == run => {
                if record.code == GATES_NOT_RUN_CODE {
                    ended = Some((at.clone(), None));
                }
                activity.errors.push(Row { at, record });
                false
            }
            // A silent worker's processes can go on sending requests.
            Payload::Inline(Body::SandboxDecision(record)) if record.run.as_str() == run => {
                activity.decisions.push(Row { at, record });
                false
            }
            Payload::Inline(Body::RunStall(measured)) if measured.run.as_str() == run => {
                // The hub measures one silence more than once.
                let same = open
                    .as_ref()
                    .is_some_and(|last| last.started_at == measured.started_at);
                if !same {
                    activity
                        .stalls
                        .extend(open.take().map(|last| stall(last, true)));
                }
                open = Some(measured);
                false
            }
            Payload::Inline(Body::RunStatus(moved)) => moved.run.as_str() == run,
            Payload::Inline(Body::RunPhase(phase)) => phase.run.as_str() == run,
            Payload::Inline(Body::RunSession(session)) => session.run.as_str() == run,
            Payload::Inline(Body::RateLimit(limit)) => limit.run.as_str() == run,
            Payload::Inline(_) | Payload::Blob { .. } => false,
        };
        if heard {
            activity
                .stalls
                .extend(open.take().map(|last| stall(last, true)));
        }
    })?;
    activity.stalls.extend(open.map(|last| stall(last, false)));
    activity.usage = totals(usage);
    activity.gates = match ended {
        None => None,
        Some((at, None)) => Some(Gates {
            at,
            commit: None,
            result: GatesResult::NotRun,
            rows: Vec::new(),
        }),
        Some((at, Some((task, gated)))) => Some(gates(repo, run, at, &task, gated)?),
    };
    Ok(activity)
}

/// Returns the gates of `task` as the step `gated` of the Run `run`, written
/// at `at`, says they ended, with the evidence the log of `repo` cites.
///
/// # Errors
///
/// Returns the store's refusal of a log that cannot be read.
fn gates(
    repo: &Repo,
    run: &str,
    at: UtcMillis,
    task: &TaskKey,
    gated: GatedRef,
) -> Result<Gates, StoreError> {
    let mut declared = Vec::new();
    // By file name. A later run of the gates writes the same files anew.
    let mut cited: HashMap<String, Evidence> = HashMap::new();
    replay_state(
        &repo.runtime_path(RuntimeKind::Log),
        |record| match record.payload {
            // Only a plan declares gates, and one applied after the step says
            // nothing of it. Each time has the same form, so its text sorts.
            Payload::Inline(Body::PlanApplied(plan)) if record.at.as_str() <= at.as_str() => {
                if let Some(row) = plan.tasks.into_iter().find(|row| row.key == *task) {
                    declared = row.gates;
                }
            }
            Payload::Inline(Body::CriterionEvidence(row)) if row.task == *task => {
                // The file stands in the folder of its Task in that of its Run.
                let mut steps = row.path.as_str().rsplit('/');
                if let (Some(name), Some(of), Some(folder)) =
                    (steps.next(), steps.next(), steps.next())
                    && of == task.as_str()
                    && folder == run
                {
                    let evidence = Evidence {
                        path: row.path.clone(),
                        sha256: row.sha256,
                    };
                    cited.insert(name.to_owned(), evidence);
                }
            }
            Payload::Inline(_) | Payload::Blob { .. } => {}
        },
    )?;
    // A record of an earlier release can say that gates failed and not which.
    if !gated.passed && gated.failed.is_empty() {
        declared.clear();
    }
    let rows = declared
        .into_iter()
        .map(|gate| Gate {
            passed: !gated.failed.contains(&gate.id),
            evidence: cited
                .get(&evidence_file_name(&gate.id, sha256_hex))
                .cloned(),
            id: gate.id,
        })
        .collect();
    Ok(Gates {
        at,
        commit: gated.commit,
        result: if gated.passed {
            GatesResult::Passed
        } else {
            GatesResult::Failed
        },
        rows,
    })
}

/// Returns the stall whose last measurement is `last`.
fn stall(last: RunStall, over: bool) -> Stall {
    Stall {
        started_at: last.started_at,
        measured_at: last.ended_at,
        gap_ms: last.gap_ms,
        over,
    }
}

/// The readings of one lane so far.
#[derive(Default)]
struct Lane {
    /// Input, output, cache read, cache write and reasoning tokens.
    tokens: [u64; 5],
    /// The replies its cumulative readings show.
    replies: usize,
    /// The per-turn readings of each model: a turn has one for each model
    /// it used.
    by_model: BTreeMap<String, usize>,
}

/// Sums the usage records `rows`, as the hub does for the budget: in each
/// lane a cumulative reading replaces the ones before it and any other adds
/// to them. Returns `None` when no record holds a count.
fn totals(rows: Vec<Row<Usage>>) -> Option<UsageTotals> {
    let mut lanes: BTreeMap<&str, Lane> = BTreeMap::new();
    let mut estimated = false;
    let counted = rows
        .iter()
        .map(|row| &row.record)
        .filter(|usage| usage.quality != UsageQuality::Unavailable);
    for usage in counted {
        estimated |= usage.quality == UsageQuality::Estimated;
        let lane = lanes.entry(&usage.lane).or_default();
        let read = [
            usage.input_tokens,
            usage.output_tokens,
            usage.cache_read_tokens,
            usage
                .cache_write_5m_tokens
                .saturating_add(usage.cache_write_1h_tokens)
                .saturating_add(usage.cache_write_unclassed_tokens),
            usage.reasoning_tokens,
        ];
        if usage.is_cumulative {
            // A provider can repeat a total without a reply in between.
            if sum(read) > sum(lane.tokens) {
                lane.replies += 1;
            }
            lane.tokens = read;
        } else {
            lane.tokens = add(lane.tokens, read);
            *lane.by_model.entry(usage.model.clone()).or_default() += 1;
        }
    }
    if lanes.is_empty() {
        return None;
    }
    let tokens = lanes
        .values()
        .fold([0; 5], |total, lane| add(total, lane.tokens));
    let turns = lanes
        .values()
        .map(|lane| lane.replies + lane.by_model.values().max().copied().unwrap_or(0))
        .sum();
    let [input, output, cache_read, cache_write, reasoning] = tokens;
    Some(UsageTotals {
        input_tokens: input,
        output_tokens: output,
        cache_read_tokens: cache_read,
        cache_write_tokens: cache_write,
        reasoning_tokens: reasoning,
        total_tokens: sum(tokens),
        turns,
        estimated,
        rows,
    })
}

fn add(left: [u64; 5], right: [u64; 5]) -> [u64; 5] {
    let mut both = left;
    for (count, more) in both.iter_mut().zip(right) {
        *count = count.saturating_add(more);
    }
    both
}

fn sum(tokens: [u64; 5]) -> u64 {
    tokens.into_iter().fold(0, u64::saturating_add)
}

/// The denials of one rule for one class of call and target.
struct Denials<'a> {
    decision: &'a SandboxDecision,
    count: usize,
    /// The position of the last one among the Run's decisions.
    last: usize,
    last_at: &'a UtcMillis,
}

/// Groups the denials among `decisions` by rule, class and target class,
/// the group with the newest denial first.
fn denials(decisions: &[Row<SandboxDecision>]) -> Vec<Denials<'_>> {
    let mut groups: HashMap<[&str; 3], Denials<'_>> = HashMap::new();
    for (last, row) in decisions.iter().enumerate() {
        let decision = &row.record;
        if decision.decision != SandboxVerdict::Deny {
            continue;
        }
        let key = [
            decision.rule_id.as_str(),
            decision.class.as_str(),
            decision.target_class.as_str(),
        ];
        let group = groups.entry(key).or_insert(Denials {
            decision,
            count: 0,
            last,
            last_at: &row.at,
        });
        group.count += 1;
        group.last = last;
        group.last_at = &row.at;
    }
    let mut groups: Vec<_> = groups.into_values().collect();
    groups.sort_unstable_by_key(|group| std::cmp::Reverse(group.last));
    groups
}

impl Activity {
    /// Writes the activity for a reader: the tokens, or that none were
    /// reported, then one line for each budget crossing, each stall, the
    /// last error, each gate and each group of denials, and the count of
    /// allowed requests. A part the Run has nothing of is left out.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of a write to `out`.
    pub fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        match &self.usage {
            None => writeln!(out, "usage: not reported")?,
            Some(usage) => writeln!(
                out,
                "usage: in {}, cached {}, out {}, total {} tokens; turns {}{}",
                usage.input_tokens.saturating_add(usage.cache_write_tokens),
                usage.cache_read_tokens,
                usage.output_tokens.saturating_add(usage.reasoning_tokens),
                usage.total_tokens,
                usage.turns,
                if usage.estimated { "; estimated" } else { "" }
            )?,
        }
        for Row { record, .. } in &self.budget {
            let level = match record.level {
                BudgetLevel::Warning => "warning",
                BudgetLevel::Exhausted => "exhausted",
            };
            writeln!(
                out,
                "budget: {level}, {} of {} in-flight tokens of all live Runs",
                record.spent, record.cap
            )?;
        }
        for stall in &self.stalls {
            writeln!(
                out,
                "stall: {}, at least {} s{}",
                stall.started_at.as_str(),
                stall.gap_ms / 1000,
                if stall.over { "" } else { ", no end recorded" }
            )?;
        }
        let last_error = self
            .errors
            .iter()
            .rev()
            .map(|row| &row.record)
            .find(|error| error.code != ERROR_OUTPUT_CODE);
        if let Some(error) = last_error {
            // The message can quote a worker or git.
            let message: Vec<String> = error.message.lines().map(plain).collect();
            writeln!(
                out,
                "last error: {}: {}",
                plain(&error.code),
                message.join("\n  ")
            )?;
        }
        if let Some(gates) = &self.gates {
            gates.text(out)?;
        }
        let denials = denials(&self.decisions);
        for group in denials.iter().take(DENIAL_LINES) {
            writeln!(
                out,
                "denied: {}  {}  {}  {} times, last {}",
                group.decision.rule_id,
                group.decision.class,
                group.decision.target_class,
                group.count,
                group.last_at.as_str()
            )?;
        }
        if denials.len() > DENIAL_LINES {
            writeln!(out, "and {} more", denials.len() - DENIAL_LINES)?;
        }
        let allowed = self
            .decisions
            .iter()
            .filter(|row| row.record.decision == SandboxVerdict::Allow)
            .count();
        if allowed > 0 {
            let noun = if allowed == 1 { "request" } else { "requests" };
            writeln!(out, "allowed: {allowed} {noun}")?;
        }
        Ok(())
    }
}

impl Gates {
    /// Writes one line for each gate, with the path of its evidence and
    /// nothing the gate printed, or one line that says why there is none.
    ///
    /// # Errors
    ///
    /// Returns the I/O error of a write to `out`.
    fn text(&self, out: &mut dyn Write) -> io::Result<()> {
        if self.rows.is_empty() {
            let line = match self.result {
                GatesResult::Passed => "none ran, the Task declares none",
                GatesResult::Failed => "failed, the log does not name which",
                GatesResult::NotRun => "no result recorded; the error gates_not_run says why",
            };
            return writeln!(out, "gates: {line}");
        }
        for gate in &self.rows {
            let evidence = match &gate.evidence {
                Some(evidence) => plain(evidence.path.as_str()),
                None => "not recorded".to_owned(),
            };
            writeln!(
                out,
                "gate {}: {}, evidence {evidence}",
                plain(&gate.id),
                if gate.passed { "passed" } else { "failed" }
            )?;
        }
        Ok(())
    }
}
