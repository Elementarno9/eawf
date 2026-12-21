//! `eawf record`: append records and evidence.

use std::fs;
use std::io::{self, Write};
use std::path::PathBuf;

use clap::{Args, Subcommand};
use eawf_cli::decode::Answer;
use eawf_model::domain::{AppendKind, RecordAppendRequest, RecordEvidenceParams};
use eawf_model::entity_read::EntityGroup;
use eawf_model::error::ErrorCode;
use eawf_model::plan::EvidenceKind;
use eawf_model::urn::{EntityKey, Urn};
use serde_json::{Value, json};

use super::Invocation;
use crate::hub_call::{self, Hub, Retry};
use crate::usage::{Failure, UsageError};

/// The verbs of `eawf record`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Append a record to the log.
    Append(Append),
    /// Record evidence for a Task criterion.
    Evidence(Evidence),
}

/// Arguments of `eawf record append`.
#[derive(Debug, Args)]
pub struct Append {
    /// Which record it is.
    #[arg(long, value_name = "KIND", value_parser = ["audit", "decision", "artifact"])]
    pub kind: String,

    /// The JSON file holding the record, one object.
    #[arg(long, value_name = "SPEC")]
    pub from_spec: PathBuf,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Arguments of `eawf record evidence`.
#[derive(Debug, Args)]
pub struct Evidence {
    /// The URN or key of the Track, Milestone, Batch, Task or Run the
    /// evidence is about.
    #[arg(value_name = "SUBJECT")]
    pub subject: String,

    /// What kind of record the evidence is.
    #[arg(long, value_name = "KIND", value_parser = ["audit", "artifact", "decision", "store_record", "external_url"])]
    pub kind: String,

    /// What the evidence shows.
    #[arg(long, value_name = "text")]
    pub summary: String,

    /// Who asks, as a principal key; the record's actor.
    #[arg(long, value_name = "PRINCIPAL")]
    pub actor: String,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// Runs `eawf record` and its verbs: `append` sends
/// `domain.record.append`, `evidence` sends
/// `runtime.delivery.record_evidence`.
///
/// # Errors
///
/// Returns the usage error of a malformed subject, the refusal of a
/// record file that is not one JSON object (exit 2), and the failures of
/// the hub call.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Append(args) => append(args, invocation),
        Command::Evidence(args) => evidence(args, invocation),
    }
}

/// Reads a closed-set word as the wire enum it names; clap admits only
/// the names of the set, so a refusal is a defect.
fn wire<T: serde::de::DeserializeOwned>(word: &str) -> Result<T, Failure> {
    serde_json::from_value(json!(word)).map_err(|error| Failure::Defect(format!("{word}: {error}")))
}

fn append(args: Append, invocation: &Invocation) -> Result<(), Failure> {
    let kind: AppendKind = wire(&args.kind)?;
    let file_refusal = |message: String| {
        hub_call::refuse(
            invocation,
            vec![hub_call::refusal(
                ErrorCode::SchemaValidationFailed,
                message,
                Some("--from-spec".to_owned()),
                "pass a file holding one JSON object",
            )],
        )
    };
    let text = fs::read_to_string(&args.from_spec).map_err(|error| {
        file_refusal(format!("cannot read {}: {error}", args.from_spec.display()))
    })?;
    let record = match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(record)) => record,
        Ok(other) => {
            return Err(file_refusal(format!(
                "{} holds {}, not one JSON object",
                args.from_spec.display(),
                other
            )));
        }
        Err(error) => {
            return Err(file_refusal(format!(
                "{} is not JSON: {error}",
                args.from_spec.display()
            )));
        }
    };
    let repo = hub_call::repository(invocation)?;
    let request = RecordAppendRequest {
        cwd: repo.main_root,
        kind,
        record,
        idempotency_key: hub_call::idempotency_key(invocation, args.retry.idempotency_key),
    };
    Hub::connect(invocation)?.finish("domain.record.append", &request, hub_call::receipt_text)
}

fn evidence(args: Evidence, invocation: &Invocation) -> Result<(), Failure> {
    let kind: EvidenceKind = wire(&args.kind)?;
    let repo = hub_call::repository(invocation)?;
    let urn = match args.subject.parse::<Urn>() {
        Ok(urn) => urn,
        Err(_) => {
            let key = subject_key(&args.subject)?;
            hub_call::urn(hub_call::project_code(invocation, &repo)?, key)?
        }
    };
    let request = RecordEvidenceParams {
        cwd: repo.main_root,
        urn,
        actor: args.actor,
        idempotency_key: hub_call::idempotency_key(invocation, args.retry.idempotency_key),
        expected_revision: None,
        kind,
        summary: args.summary,
    };
    Hub::connect(invocation)?.finish("runtime.delivery.record_evidence", &request, evidence_text)
}

/// Reads an evidence subject given as a key: a Milestone, Batch, Run or
/// Track key by its prefix, else a Task key.
fn subject_key(word: &str) -> Result<EntityKey, Failure> {
    let parsed = word
        .parse()
        .map(EntityKey::Milestone)
        .or_else(|_| word.parse().map(EntityKey::Batch))
        .or_else(|_| word.parse().map(EntityKey::Run))
        .or_else(|_| word.parse().map(EntityKey::Track))
        .or_else(|_| word.parse().map(EntityKey::Task));
    parsed.map_err(|_| {
        UsageError {
            message: format!("{word} is neither a URN nor a key of an entity with evidence"),
            entity_ref: Some(word.to_owned()),
            remediation: format!(
                "pass the URN or key of a Track, Milestone, Batch, Task or Run; list Tasks with eawf {} list",
                EntityGroup::Task.as_str()
            ),
        }
        .into()
    })
}

/// Renders the answer of `record evidence`: the evidence row, and whether
/// this call filed it.
fn evidence_text(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let Answer::RecordEvidence(recorded) = answer else {
        return writeln!(out, "{}", serde_json::to_string(answer).unwrap_or_default());
    };
    let replayed = if recorded.created { "" } else { " (replayed)" };
    writeln!(out, "evidence {}{replayed}", recorded.evidence_ref)
}

#[cfg(test)]
mod tests {
    use eawf_model::urn::EntityKey;

    use super::subject_key;

    #[test]
    fn subject_key_reads_a_key_by_its_prefix_and_refuses_other_words() {
        let kinds = [
            ("MLS-0012", "milestone"),
            ("BAT-0411", "batch"),
            ("RUN-00000412", "run"),
            ("TRK-CORE", "track"),
            ("ABC-0042", "task"),
        ];
        for (word, kind) in kinds {
            let found = match subject_key(word).ok() {
                Some(EntityKey::Milestone(_)) => "milestone",
                Some(EntityKey::Batch(_)) => "batch",
                Some(EntityKey::Run(_)) => "run",
                Some(EntityKey::Track(_)) => "track",
                Some(EntityKey::Task(_)) => "task",
                Some(
                    EntityKey::PlanRevision(_)
                    | EntityKey::Decision(_)
                    | EntityKey::Question(_)
                    | EntityKey::QuestionSet(_),
                )
                | None => "none",
            };
            assert_eq!(found, kind, "{word}");
        }
        for word in ["", "D104", "abc", "abc-0042"] {
            assert!(subject_key(word).is_err(), "{word:?}");
        }
    }
}
