//! What one L4 replay reads and writes, resolved from the environment, and
//! the replay itself: every RPC read of the recording sent to a hub serving
//! the shadow import of its pre-exchange tree and compared with the record.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use eawf_model::operations::OPERATIONS;
use serde_json::{Map, Value, json};

use crate::compare;
use crate::corpus::{self, CorpusError, Exchange, Surface, TreeRow, Trees};
use crate::hub::{Home, HubError, Transport};
use crate::mapping::{self, Mapped, Rules};
use crate::normalise::remove;
use crate::report::{ExchangeReport, Report};

/// The members of a JSON-RPC 2.0 request; the replay sends a recorded
/// frame with these only, since a member outside them belongs to the 0.7.4
/// client that sent it.
const MEMBERS: [&str; 4] = ["jsonrpc", "id", "method", "params"];

/// The request field the replay fills with the replaying shadow when the
/// mapping says the Rust request carries it.
const CWD: &str = "rpc.request.params.cwd";

/// The scrubbed corpus subset committed beside the harness.
pub fn committed_corpus() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/parity/fixtures")
}

/// One replay of one recording.
#[derive(Debug)]
pub struct Replay {
    /// The folder that holds `corpus/<recording>/`.
    pub corpus: PathBuf,
    /// The folder of the recording replayed.
    pub recording: PathBuf,
    /// The report file written.
    pub report: PathBuf,
    /// The transport the frames go over.
    pub transport: Transport,
}

/// Why a replay wrote no report.
#[derive(Debug, thiserror::Error)]
pub enum ReplayError {
    #[error("the corpus has {} errors:\n{}", .0.len(), list(.0))]
    Corpus(Vec<CorpusError>),
    #[error("EAWF_PARITY_TRANSPORT is {value:?}, not socket or pipe")]
    Transport { value: OsString },
    #[error("start the replay runtime: {0}")]
    Runtime(io::Error),
    #[error("replay {exchange}: {source}")]
    Hub { exchange: String, source: HubError },
    #[error("write the report {}: {source}", path.display())]
    Write { path: PathBuf, source: io::Error },
}

/// What the replay does with one exchange.
enum Step<'a> {
    /// Not sent: a CLI exchange, or a mutating one, which a shadow refuses.
    NotServed,
    /// Sent to a hub serving the shadow import of this tree; a protocol
    /// probe reads none.
    Serve(Option<&'a TreeRow>),
}

fn list(errors: &[CorpusError]) -> String {
    errors.iter().map(|error| format!("- {error}\n")).collect()
}

impl Replay {
    /// Resolves the replay from the variables `var` reads:
    /// `EAWF_PARITY_CORPUS` (default: the committed subset),
    /// `EAWF_PARITY_RECORDING` (default: the newest recording),
    /// `EAWF_PARITY_REPORT` (default: `parity/report.json` in the target
    /// folder) and `EAWF_PARITY_TRANSPORT` (default: the host's endpoint).
    ///
    /// # Errors
    ///
    /// Returns [`ReplayError::Transport`] for a transport name other than
    /// `socket` or `pipe`, and [`ReplayError::Corpus`] with the error of
    /// [`corpus::newest_recording`] when no recording is named and none can
    /// be found.
    pub fn from_env(var: impl Fn(&str) -> Option<OsString>) -> Result<Self, ReplayError> {
        let transport = Transport::from_env(var("EAWF_PARITY_TRANSPORT"))
            .map_err(|value| ReplayError::Transport { value })?;
        let corpus = var("EAWF_PARITY_CORPUS").map_or_else(committed_corpus, PathBuf::from);
        let recording = match var("EAWF_PARITY_RECORDING") {
            Some(name) => corpus.join("corpus").join(name),
            None => corpus::newest_recording(&corpus)
                .map_err(|error| ReplayError::Corpus(vec![error]))?,
        };
        let report = var("EAWF_PARITY_REPORT").map_or_else(
            // Integration tests see the test scratch folder only; the report
            // sits beside it in the target folder, wherever that is.
            || {
                Path::new(env!("CARGO_TARGET_TMPDIR"))
                    .join("..")
                    .join("parity")
                    .join("report.json")
            },
            PathBuf::from,
        );
        Ok(Self {
            corpus,
            recording,
            report,
            transport,
        })
    }

    /// Loads the recording, its mapping, intended rows and trees, replays
    /// every RPC read and protocol probe, classes every exchange and writes
    /// the report.
    ///
    /// # Returns
    ///
    /// The report written.
    ///
    /// # Errors
    ///
    /// Returns [`ReplayError::Corpus`] with every corpus error, before any
    /// exchange is compared and without writing a report: a damaged record
    /// or row, a mapping or intended row that does not parse or is refused,
    /// an RPC operation that is neither in the operation index nor mapped,
    /// a mapping naming an operation the index lacks, and a read whose tree
    /// the corpus lacks. Returns [`ReplayError::Hub`] when an exchange
    /// cannot be replayed, [`ReplayError::Runtime`] when no runtime starts
    /// and [`ReplayError::Write`] when the report cannot be written.
    pub fn run(&self) -> Result<Report, ReplayError> {
        let exchanges = corpus::load(&self.recording).map_err(ReplayError::Corpus)?;
        let rules = Rules::load(&self.corpus);
        let trees = corpus::trees(&self.corpus);
        let (rules, trees) = match (rules, trees) {
            (Ok(rules), Ok(trees)) => (rules, trees),
            (rules, trees) => {
                let mut errors = rules.err().unwrap_or_default();
                errors.extend(trees.err().unwrap_or_default());
                return Err(ReplayError::Corpus(errors));
            }
        };
        let steps = plan(&exchanges, &rules, &trees).map_err(ReplayError::Corpus)?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .map_err(ReplayError::Runtime)?;
        let mut rows = Vec::with_capacity(exchanges.len());
        for (exchange, step) in exchanges.iter().zip(steps) {
            rows.push(match step {
                Step::NotServed => ExchangeReport::not_served(exchange, &rules),
                Step::Serve(tree) => {
                    let replayed = self
                        .replay(&runtime, exchange, &rules, &trees, tree)
                        .map_err(|source| ReplayError::Hub {
                            exchange: exchange.row.exchange.clone(),
                            source,
                        })?;
                    compare::exchange(exchange, &replayed, &rules)
                }
            });
        }
        let report = Report::new(rows);
        report
            .write(&self.report)
            .map_err(|source| ReplayError::Write {
                path: self.report.clone(),
                source,
            })?;
        Ok(report)
    }

    /// Sends `exchange` to a hub serving the shadow import of `tree`.
    ///
    /// # Returns
    ///
    /// The replayed record: the expected record with the replay's context
    /// and the frame sent and answer read as its `rpc`.
    fn replay(
        &self,
        runtime: &tokio::runtime::Runtime,
        exchange: &Exchange,
        rules: &Rules,
        trees: &Trees,
        tree: Option<&TreeRow>,
    ) -> Result<Value, HubError> {
        let expected = compare::expect(&exchange.record, rules, exchange.row.kind.as_deref());
        let home = Home::new(trees, tree)?;
        let request = frame(&expected, home.shadow.as_deref());
        let line = request
            .as_str()
            .map_or_else(|| request.to_string(), str::to_owned);
        let answer = runtime.block_on(home.send(self.transport, &line))?;
        let response = serde_json::from_str(&answer).unwrap_or(Value::String(answer));
        let mut record = expected.record;
        record["context"] = home.context();
        record["rpc"] = json!({"request": request, "response": response});
        remove(&mut record, "template");
        Ok(record)
    }
}

/// Decides what the replay does with each exchange.
///
/// # Errors
///
/// Returns every exchange the corpus cannot replay: an RPC operation that
/// is neither in the operation index nor mapped (a protocol probe excepted),
/// a mapping naming an operation the index lacks, and a read without a
/// tree.
fn plan<'a>(
    exchanges: &[Exchange],
    rules: &Rules,
    trees: &'a Trees,
) -> Result<Vec<Step<'a>>, Vec<CorpusError>> {
    let mut steps = Vec::with_capacity(exchanges.len());
    let mut errors = Vec::new();
    for exchange in exchanges {
        let row = &exchange.row;
        if row.surface == Surface::Cli {
            steps.push(Step::NotServed);
            continue;
        }
        let entry = rules.mapping.get(&row.operation);
        let name = entry.map_or(row.operation.as_str(), |entry| &entry.rust_operation);
        let indexed = OPERATIONS.iter().find(|operation| operation.name == name);
        let step = match (indexed, entry) {
            (Some(operation), _) if operation.mutating => Ok(Step::NotServed),
            (Some(_), _) => trees
                .of(&row.exchange)
                .map(|tree| Step::Serve(Some(tree)))
                .ok_or_else(|| CorpusError::NoTree {
                    exchange: row.exchange.clone(),
                }),
            (None, Some(entry)) => Err(CorpusError::UnknownTarget {
                exchange: row.exchange.clone(),
                rust_operation: entry.rust_operation.clone(),
            }),
            (None, None) if is_protocol_probe(row.kind.as_deref()) => Ok(Step::Serve(None)),
            (None, None) => Err(CorpusError::Unmapped {
                exchange: row.exchange.clone(),
                operation: row.operation.clone(),
            }),
        };
        match step {
            Ok(step) => steps.push(step),
            Err(error) => errors.push(error),
        }
    }
    if errors.is_empty() {
        Ok(steps)
    } else {
        Err(errors)
    }
}

/// Whether an exchange labelled `kind` provokes a JSON-RPC protocol
/// refusal on purpose: a frame that is not JSON or names no method, whose
/// operation is no operation at all.
fn is_protocol_probe(kind: Option<&str>) -> bool {
    kind.is_some_and(|kind| kind.starts_with("refusal:-32"))
}

/// The frame the replay sends for `expected`: a raw frame exactly as the
/// template wrote it; otherwise the JSON-RPC 2.0 members of the request,
/// with `cwd` set to the replaying `shadow` when the mapping adds it.
pub fn frame(expected: &Mapped, shadow: Option<&Path>) -> Value {
    let request = expected
        .record
        .pointer("/rpc/request")
        .cloned()
        .unwrap_or(Value::Null);
    if expected.record.pointer("/template/raw").is_some() {
        return request;
    }
    let Value::Object(fields) = request else {
        return request;
    };
    let mut frame: Map<String, Value> = fields
        .into_iter()
        .filter(|(member, _)| MEMBERS.contains(&member.as_str()))
        .collect();
    if let Some(shadow) = shadow
        && mapping::adds(&expected.declared, CWD)
        && let Some(params) = frame.get_mut("params").and_then(Value::as_object_mut)
    {
        params.insert("cwd".to_owned(), Value::from(shadow.display().to_string()));
    }
    Value::Object(frame)
}
