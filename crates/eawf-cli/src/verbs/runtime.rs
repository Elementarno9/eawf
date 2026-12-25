//! `eawf runtime`: certify the installed runtime harnesses.

use std::io::{self, Write};

use clap::{Args, Subcommand, ValueEnum};
use eawf_cli::decode::Answer;
use eawf_model::error::{ErrorCode, OkStatus, SuccessEnvelope, render_json};
use eawf_model::runtime_ops::{
    CertificationRequest, CertifiedRuntime, CertifyOutcome, CertifyStageResult, ProbeCheck,
    ProbeFailure,
};

use super::Invocation;
use crate::hub_call::{self, Hub, Retry};
use crate::usage::Failure;

/// The operation `eawf runtime certify` sends.
const CERTIFY: &str = "conformance.certify";

/// The verbs of `eawf runtime`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Probe the installed runtime and record whether its version is certified.
    Certify(Certify),
}

/// Arguments of `eawf runtime certify`.
#[derive(Debug, Args)]
pub struct Certify {
    /// The runtime to probe.
    #[arg(value_name = "RUNTIME", value_enum)]
    pub runtime: Runtime,

    /// The idempotency key.
    #[command(flatten)]
    pub retry: Retry,
}

/// A runtime `eawf runtime certify` probes.
#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum Runtime {
    /// Claude Code, for the `cli` driver.
    #[value(name = "claude-code")]
    ClaudeCode,
}

/// Runs `eawf runtime` and its verbs.
///
/// # Errors
///
/// Returns the failures of [`Hub::connect`] and [`Hub::ask`], such as the
/// hub's refusal when no `claude` is on its `PATH`; a refusal with
/// `driver_not_certified` once the outcome of a failed probe is printed;
/// and a defect when the answer cannot be read or printed.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let Command::Certify(args) = command;
    let request = CertificationRequest {
        runtime: match args.runtime {
            Runtime::ClaudeCode => CertifiedRuntime::ClaudeCode,
        },
        idempotency_key: hub_call::idempotency_key(invocation, args.retry.idempotency_key),
    };
    let answer = Hub::connect(invocation)?.ask(CERTIFY, &request)?;
    let defect = |error: io::Error| Failure::Defect(error.to_string());
    let result = stage_result(&answer).map_err(defect)?;
    let certified = result.outcome == CertifyOutcome::Passed;
    let mut stdout = io::stdout().lock();
    if !invocation.json {
        certify_text(&result, &mut stdout).map_err(defect)?;
    } else if certified {
        let envelope = SuccessEnvelope {
            status: OkStatus::Ok,
            operation: invocation.verb.clone(),
            result: &result,
        };
        let text = render_json(&envelope).map_err(|error| Failure::Defect(error.to_string()))?;
        writeln!(stdout, "{text}").map_err(defect)?;
    }
    drop(stdout);
    if certified {
        return Ok(());
    }
    // JSON mode prints one document, so there the refusal alone names the
    // version, the program and every failed check.
    Err(hub_call::refuse(
        invocation,
        vec![hub_call::refusal(
            ErrorCode::DriverNotCertified,
            not_certified(&result),
            Some(result.program.display().to_string()),
            "repair what the failed checks name, then certify again",
        )],
    ))
}

/// Reads the hub's answer to the certify operation.
fn stage_result(answer: &Answer) -> io::Result<CertifyStageResult> {
    let value = serde_json::to_value(answer).map_err(io::Error::other)?;
    serde_json::from_value(value)
        .map_err(|error| io::Error::other(format!("the {CERTIFY} answer cannot be read: {error}")))
}

/// Returns the refusal text of the failed probe `result`: the version and
/// each failed check.
fn not_certified(result: &CertifyStageResult) -> String {
    let checks: Vec<String> = result.failures.iter().map(failed_check).collect();
    format!(
        "providers.claude.driver = cli is not certified for Claude Code {}: {}",
        version(result),
        checks.join("; ")
    )
}

/// Returns the version the probed program printed, in words when it
/// printed none.
fn version(result: &CertifyStageResult) -> &str {
    if result.version.is_empty() {
        "of no version"
    } else {
        &result.version
    }
}

/// Returns the name of a failed check and what it found.
fn failed_check(failure: &ProbeFailure) -> String {
    let check = match failure.check {
        ProbeCheck::Version => "version",
        ProbeCheck::HelpFlags => "help_flags",
        ProbeCheck::Login => "login",
        ProbeCheck::Turn => "turn",
    };
    format!("{check}: {}", failure.detail)
}

/// Writes the probed version and its outcome, then one line per failed
/// check.
fn certify_text(result: &CertifyStageResult, out: &mut dyn Write) -> io::Result<()> {
    let runtime = match result.runtime {
        CertifiedRuntime::ClaudeCode => "claude-code",
    };
    let version = version(result);
    let outcome = match result.outcome {
        CertifyOutcome::Passed => "certified",
        CertifyOutcome::Failed => "not certified",
    };
    writeln!(
        out,
        "{runtime} {version} at {}: {outcome}",
        result.program.display()
    )?;
    for failure in &result.failures {
        writeln!(out, "  {}", failed_check(failure))?;
    }
    Ok(())
}
