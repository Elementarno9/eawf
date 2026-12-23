//! `eawf runtime`: certify the installed runtime harnesses.

use std::io::{self, Write};

use clap::{Args, Subcommand, ValueEnum};
use eawf_cli::decode::Answer;
use eawf_model::runtime_ops::{
    CertificationRequest, CertifiedRuntime, CertifyOutcome, CertifyStageResult, ProbeCheck,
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
/// Returns the failures of [`Hub::connect`] and [`Hub::finish`]: the
/// hub's refusal when no `claude` is on its `PATH`.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let Command::Certify(args) = command;
    let request = CertificationRequest {
        runtime: match args.runtime {
            Runtime::ClaudeCode => CertifiedRuntime::ClaudeCode,
        },
        idempotency_key: hub_call::idempotency_key(invocation, args.retry.idempotency_key),
    };
    Hub::connect(invocation)?.finish(CERTIFY, &request, certify_text)
}

/// Writes the probed version and its outcome, then one line per failed
/// check.
fn certify_text(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let value = serde_json::to_value(answer).map_err(io::Error::other)?;
    let result: CertifyStageResult = serde_json::from_value(value).map_err(|error| {
        io::Error::other(format!("the {CERTIFY} answer cannot be read: {error}"))
    })?;
    let runtime = match result.runtime {
        CertifiedRuntime::ClaudeCode => "claude-code",
    };
    let version = if result.version.is_empty() {
        "of no version"
    } else {
        &result.version
    };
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
        let check = match failure.check {
            ProbeCheck::Version => "version",
            ProbeCheck::HelpFlags => "help_flags",
            ProbeCheck::Login => "login",
            ProbeCheck::Turn => "turn",
        };
        writeln!(out, "  {check}: {}", failure.detail)?;
    }
    Ok(())
}
