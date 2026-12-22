//! The output envelope and the error format: one JSON document on stdout
//! with `--json`, else the verb's rendering on stdout and errors on stderr
//! as `error:`, `hint:` and `exit_code:` lines.

use std::io::{self, Write};

use eawf_model::error::{
    DomainError, ErrorCode, ExitCode, OkStatus, RefusalEnvelope, SuccessEnvelope, render_json,
};

use crate::client::{Answered, ClientError};
use crate::decode::Answer;

/// How a verb prints its outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The human rendering on stdout and errors on stderr.
    Text,
    /// Exactly one JSON document on stdout, success or failure.
    Json,
}

/// Prints the outcome of one operation and returns the status the process
/// exits with.
///
/// `command` is the command path, such as `milestone show`. `text` renders
/// a successful answer in text mode; JSON mode prints the answer as the
/// envelope's `result`. A failure prints the refusal envelope on stdout in
/// JSON mode, or its error lines on stderr in text mode, and nothing else.
///
/// # Errors
///
/// Returns the I/O error of a write to `stdout` or `stderr`, or of `text`.
pub fn emit(
    command: &str,
    mode: Mode,
    outcome: Result<Answered, ClientError>,
    text: impl FnOnce(&Answer, &mut dyn Write) -> io::Result<()>,
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
) -> io::Result<ExitCode> {
    match outcome {
        Ok(answered) => {
            match mode {
                Mode::Json => print_json(
                    stdout,
                    &SuccessEnvelope {
                        status: OkStatus::Ok,
                        operation: command.to_owned(),
                        result: &answered.answer,
                    },
                )?,
                Mode::Text => text(&answered.answer, stdout)?,
            }
            Ok(ExitCode::Ok)
        }
        Err(error) => {
            let envelope = refusal(command, &error);
            match mode {
                Mode::Json => print_json(stdout, &envelope)?,
                Mode::Text => print_text(stderr, &envelope)?,
            }
            Ok(envelope.exit)
        }
    }
}

/// Builds the refusal envelope of a failed operation. A failure with no
/// code of the closed set has an empty `errors` and the failure itself as
/// its `message`: a hub of another user exits `DAEMON_UNREACHABLE`, and a
/// defect on one side of the wire exits `INTERNAL_ERROR`.
fn refusal(command: &str, error: &ClientError) -> RefusalEnvelope {
    let hub = |code: ErrorCode, message: String, remediation: &str| {
        vec![DomainError {
            code,
            message,
            entity_ref: None,
            guard: None,
            remediation: remediation.to_owned(),
        }]
    };
    let (exit, errors) = match error {
        ClientError::Unsupervised(_) => (
            ExitCode::DaemonUnreachable,
            hub(
                ErrorCode::HubUnsupervised,
                "hub not supervised".to_owned(),
                "run eawf hub install",
            ),
        ),
        ClientError::SocketFolder(folder) => (
            ExitCode::DaemonUnreachable,
            hub(
                ErrorCode::HubUnreachable,
                folder.to_string(),
                "remove the folder, or give it to this user with mode 0700",
            ),
        ),
        ClientError::Unreachable(_) => (
            ExitCode::DaemonUnreachable,
            hub(
                ErrorCode::HubUnreachable,
                "hub did not answer within 30 s".to_owned(),
                "run eawf hub status",
            ),
        ),
        ClientError::ProtocolMismatch { .. } => (
            ExitCode::DaemonUnreachable,
            hub(
                ErrorCode::HubProtocolMismatch,
                error.to_string(),
                "run eawf hub restart",
            ),
        ),
        ClientError::Refused {
            operation, errors, ..
        } => (
            errors
                .first()
                .and_then(|first| first.code.exit_for_operation(operation))
                .unwrap_or(ExitCode::InternalError),
            errors.clone(),
        ),
        ClientError::Unauthorized(_) => (ExitCode::DaemonUnreachable, Vec::new()),
        ClientError::UnknownOperation(_)
        | ClientError::Rpc { .. }
        | ClientError::Frame(_)
        | ClientError::Decode { .. } => (ExitCode::InternalError, Vec::new()),
    };
    let message = errors.is_empty().then(|| error.to_string());
    RefusalEnvelope {
        operation: command.to_owned(),
        exit,
        errors,
        message,
        correlation_id: error.correlation_id().map(|id| id.to_string()),
    }
}

fn print_json<T: serde::Serialize>(stdout: &mut dyn Write, document: &T) -> io::Result<()> {
    let rendered = render_json(document).map_err(io::Error::other)?;
    writeln!(stdout, "{rendered}")
}

/// Writes the error lines: the envelope's code-less cause when it has
/// one, per refusal its cause, then its next step when it has one, then
/// one exit line.
fn print_text(stderr: &mut dyn Write, envelope: &RefusalEnvelope) -> io::Result<()> {
    if let Some(message) = &envelope.message {
        writeln!(stderr, "error: {message}")?;
    }
    for refusal in &envelope.errors {
        writeln!(stderr, "error: {}", refusal.message)?;
        if !refusal.remediation.is_empty() {
            writeln!(stderr, "hint: {}", refusal.remediation)?;
        }
    }
    writeln!(
        stderr,
        "exit_code: {} ({})",
        envelope.exit.code(),
        envelope.exit.name()
    )
}
