//! The typed decode of an operation's result: a domain refusal, or the
//! result type the operation index names for it.

use std::fmt;

use eawf_layout::Repo;
use eawf_model::domain::RecordEvidenceAnswer;
use eawf_model::entity_read::{EntityListResult, EntityShowResult};
use eawf_model::error::{DomainError, RefusedStatus};
use eawf_model::hub_control::{
    ConfigProposeAnswer, HubDrainAnswer, ShutdownResult, StoreUpgradeAnswer,
};
use eawf_model::job::{JobControlAnswer, JobFolderError, JobStartAnswer};
use eawf_model::operations::Operation;
use eawf_model::projection::RouteProjection;
use eawf_model::protocol::{PingResult, StatusResult};
use eawf_model::question_read::QuestionView;
use eawf_model::release::ReleaseView;
use eawf_model::repo_ops::{
    DomainEnvelope, RepoEntry, RepoHandoverAnswer, RepoInitAnswer, RepoPruneAnswer,
    RepoRemoveAnswer, WorkspaceResult,
};
use eawf_model::subscribe::SubscribeAck;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The typed result of one operation, one variant per result type of the
/// operation index.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Answer {
    /// `config.propose`.
    ConfigPropose(ConfigProposeAnswer),
    /// `daemon.ping`, its protocol checked as `<major>.<minor>`.
    Ping(PingResult),
    /// `daemon.shutdown`.
    Shutdown(ShutdownResult),
    /// `daemon.status`.
    Status(StatusResult),
    /// The `domain.*` and `planning.plan_revision.*` mutations.
    Domain(DomainEnvelope),
    /// `entity.list`.
    EntityList(EntityListResult),
    /// `entity.show`.
    EntityShow(EntityShowResult),
    /// `hub.drain`.
    HubDrain(HubDrainAnswer),
    /// `job.control`.
    JobControl(JobControlAnswer),
    /// `job.start`, its folder checked against its kind's root.
    JobStart(JobStartAnswer),
    /// `projection.read`.
    Projection(RouteProjection),
    /// `projection.subscribe`.
    Subscribe(SubscribeAck),
    /// `question.read`.
    Question(QuestionView),
    /// `release.show`.
    Release(ReleaseView),
    /// `repo.add` and `repo.move`.
    Repo(RepoEntry),
    /// `repo.handover`.
    RepoHandover(RepoHandoverAnswer),
    /// `repo.init`.
    RepoInit(RepoInitAnswer),
    /// `repo.prune`.
    RepoPrune(RepoPruneAnswer),
    /// `repo.remove`.
    RepoRemove(RepoRemoveAnswer),
    /// `runtime.delivery.record_evidence`.
    RecordEvidence(RecordEvidenceAnswer),
    /// `store.upgrade`.
    StoreUpgrade(StoreUpgradeAnswer),
    /// `workspace.add` and `workspace.member`.
    Workspace(WorkspaceResult),
    /// The result of an operation whose result type has no Rust definition
    /// yet, kept as the JSON the hub sent.
    Untyped(Value),
}

/// What the hub answered to one operation.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply<T> {
    /// The operation succeeded with this result.
    Ok(T),
    /// The operation was refused; never empty.
    Refused(Vec<DomainError>),
}

/// A result the client cannot read as its operation's result.
#[derive(Debug)]
pub enum DecodeError {
    /// The result does not match the type named for it.
    Shape {
        /// The type the result was read as.
        result_type: &'static str,
        /// What the reader refused.
        source: serde_json::Error,
    },
    /// A ping whose protocol is not `<major>.<minor>`.
    Protocol(String),
    /// A refusal that lists no error.
    EmptyRefusal,
    /// A `job.start` answer whose folder is not under its kind's root.
    JobFolder(JobFolderError),
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Shape {
                result_type,
                source,
            } => write!(f, "the hub's answer is not a {result_type}: {source}"),
            Self::Protocol(protocol) => {
                write!(f, "the hub's protocol {protocol:?} is not <major>.<minor>")
            }
            Self::EmptyRefusal => f.write_str("the hub refused with no error"),
            Self::JobFolder(error) => write!(f, "the hub's job.start answer is refused: {error}"),
        }
    }
}

impl std::error::Error for DecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Shape { source, .. } => Some(source),
            Self::Protocol(_) | Self::EmptyRefusal => None,
            Self::JobFolder(error) => Some(error),
        }
    }
}

/// The type name a refusal is read as.
const REFUSAL_TYPE: &str = "refusal";

/// A domain refusal: a result whose `status` is `refused`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Refusal {
    #[serde(rename = "status")]
    _status: RefusedStatus,
    #[serde(rename = "operation")]
    _operation: String,
    errors: Vec<DomainError>,
}

/// Decodes the result the hub sent for `operation`: a refusal when its
/// `status` is `refused`, else the result type the operation index names.
/// A `job.start` answer decodes only when its folder lies under the job
/// root of its kind.
///
/// # Errors
///
/// Returns [`DecodeError::Shape`] when the result is not its type,
/// [`DecodeError::Protocol`] for a ping whose protocol is not
/// `<major>.<minor>`, [`DecodeError::EmptyRefusal`] for a refusal with no
/// error, and [`DecodeError::JobFolder`] for a job folder outside its
/// kind's root.
pub fn decode(operation: &Operation, result: Value) -> Result<Reply<Answer>, DecodeError> {
    refusal_or(result, |result| {
        let name = operation.result_type;
        Ok(match name {
            "ConfigProposeAnswer" => Answer::ConfigPropose(typed(name, result)?),
            "PingResult" => Answer::Ping(ping(result)?),
            "ShutdownResult" => Answer::Shutdown(typed(name, result)?),
            "StatusResult" => Answer::Status(typed(name, result)?),
            "DomainEnvelope" => Answer::Domain(typed(name, result)?),
            "EntityListResult" => Answer::EntityList(typed(name, result)?),
            "EntityShowResult" => Answer::EntityShow(typed(name, result)?),
            "HubDrainAnswer" => Answer::HubDrain(typed(name, result)?),
            "JobControlAnswer" => Answer::JobControl(typed(name, result)?),
            "JobStartAnswer" => {
                let answer: JobStartAnswer = typed(name, result)?;
                let root = answer
                    .kind
                    .root(Repo::RESEARCH_DIR_REL, Repo::SPIKES_DIR_REL);
                answer.check_folder(root).map_err(DecodeError::JobFolder)?;
                Answer::JobStart(answer)
            }
            "RouteProjection" => Answer::Projection(typed(name, result)?),
            "SubscribeAck" => Answer::Subscribe(typed(name, result)?),
            "QuestionView" => Answer::Question(typed(name, result)?),
            "ReleaseView" => Answer::Release(typed(name, result)?),
            "RepoEntry" => Answer::Repo(typed(name, result)?),
            "RepoHandoverAnswer" => Answer::RepoHandover(typed(name, result)?),
            "RepoInitAnswer" => Answer::RepoInit(typed(name, result)?),
            "RepoPruneAnswer" => Answer::RepoPrune(typed(name, result)?),
            "RepoRemoveAnswer" => Answer::RepoRemove(typed(name, result)?),
            "RecordEvidenceAnswer" => Answer::RecordEvidence(typed(name, result)?),
            "StoreUpgradeAnswer" => Answer::StoreUpgrade(typed(name, result)?),
            "WorkspaceResult" => Answer::Workspace(typed(name, result)?),
            _ => Answer::Untyped(result),
        })
    })
}

/// Decodes the result of `daemon.ping`, which the client reads before it
/// sends any other operation.
pub(crate) fn decode_ping(result: Value) -> Result<Reply<PingResult>, DecodeError> {
    refusal_or(result, ping)
}

/// Returns the major of a `<major>.<minor>` protocol version, or `None`
/// when the version is not two decimal numbers.
pub(crate) fn protocol_major(protocol: &str) -> Option<u32> {
    let (major, minor) = protocol.split_once('.')?;
    let decimal = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    if !decimal(minor) || minor.parse::<u32>().is_err() || !decimal(major) {
        return None;
    }
    major.parse().ok()
}

fn ping(result: Value) -> Result<PingResult, DecodeError> {
    let ping: PingResult = typed("PingResult", result)?;
    match protocol_major(&ping.protocol) {
        Some(_) => Ok(ping),
        None => Err(DecodeError::Protocol(ping.protocol)),
    }
}

fn refusal_or<T>(
    result: Value,
    answer: impl FnOnce(Value) -> Result<T, DecodeError>,
) -> Result<Reply<T>, DecodeError> {
    if result.get("status").and_then(Value::as_str) != Some("refused") {
        return answer(result).map(Reply::Ok);
    }
    let refusal: Refusal = typed(REFUSAL_TYPE, result)?;
    if refusal.errors.is_empty() {
        return Err(DecodeError::EmptyRefusal);
    }
    Ok(Reply::Refused(refusal.errors))
}

fn typed<T: DeserializeOwned>(result_type: &'static str, result: Value) -> Result<T, DecodeError> {
    serde_json::from_value(result).map_err(|source| DecodeError::Shape {
        result_type,
        source,
    })
}
