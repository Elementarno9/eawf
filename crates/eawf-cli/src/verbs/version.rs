//! `eawf version`: print the eawf version.

use serde_json::json;

use super::{Invocation, VERSION};
use crate::cli::{print_envelope, print_text};
use crate::usage::Failure;

/// Arguments of `eawf version`.
#[derive(Debug, clap::Args)]
pub struct Args {}

/// Runs `eawf version`: prints `eawf <version>`, or the version as one
/// JSON document.
///
/// # Errors
///
/// Returns the defect of a document that does not serialize.
pub fn handle(_args: Args, invocation: &Invocation) -> Result<(), Failure> {
    if invocation.json {
        return print_envelope(&invocation.verb, json!({ "version": VERSION }));
    }
    print_text(&format!("eawf {VERSION}\n"));
    Ok(())
}
