//! `eawf help`: print the help text of a group or verb.

use super::Invocation;
use crate::cli::{self, print_text, tree};
use crate::usage::Failure;

/// Arguments of `eawf help`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The words of the group or verb, such as plan submit; the whole command line when none.
    #[arg(value_name = "verb")]
    pub words: Vec<String>,
}

/// Runs `eawf help`: prints what `--help` prints for the named group or
/// verb.
///
/// # Errors
///
/// Returns an unknown-command usage error for a word no group knows.
pub fn handle(args: Args, _invocation: &Invocation) -> Result<(), Failure> {
    let root = tree();
    let walk = cli::walk(&root, &args.words);
    print_text(&cli::help(&root, &walk)?);
    Ok(())
}
