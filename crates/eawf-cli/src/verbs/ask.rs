//! `eawf ask`: open a question set read from a payload file.

use eawf_model::question::QuestionSet;

use super::{DEV5, Invocation, not_built};
use crate::payload::{self, Payload, PayloadArgs};
use crate::usage::Failure;

/// Arguments of `eawf ask`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The flags of a payload verb.
    #[command(flatten)]
    pub payload: PayloadArgs,
}

/// Runs `eawf ask`: `--example` prints the example request and
/// `--check` validates a payload file, sending nothing.
///
/// # Errors
///
/// Returns the usage error naming the release planned to build the verb,
/// the refusals of a payload file that fails its schema (exit 2), and the
/// defect of an example that does not build.
pub fn handle(args: Args, invocation: &Invocation) -> Result<(), Failure> {
    if args.payload.example {
        payload::print_example(Payload::QuestionSet)
    } else if args.payload.check {
        payload::check::<QuestionSet>(invocation, Payload::QuestionSet, &args.payload)
    } else {
        Err(not_built(invocation, DEV5).into())
    }
}
