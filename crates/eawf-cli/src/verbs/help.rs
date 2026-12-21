//! `eawf help`: print the help text of a group or verb.

use serde_json::json;

use super::{DEV4, Invocation, word_not_built};
use crate::cli::{self, print_envelope, print_text, tree};
use crate::usage::Failure;

/// The help topics of eawf 0.7.4, which this release parses and does not
/// build.
const TOPICS: [&str; 8] = [
    "exit-codes",
    "daemon",
    "profiles",
    "urns",
    "migration",
    "upgrade-from-0.6",
    "streaming",
    "limitations",
];

/// Arguments of `eawf help`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The words of the group or verb, such as plan submit; the whole command line when none.
    #[arg(value_name = "verb")]
    pub words: Vec<String>,
}

/// Runs `eawf help`: prints what `--help` prints for the named group or
/// verb, with `--json` as the `text` of the success envelope.
///
/// # Errors
///
/// Returns the usage error of a 0.7.4 help topic, which this release
/// does not build, an unknown-command usage error for a word no group
/// knows, and the defect of an envelope that does not serialize.
pub fn handle(args: Args, invocation: &Invocation) -> Result<(), Failure> {
    let root = tree();
    if let Some(topic) = args.words.first()
        && TOPICS.contains(&topic.as_str())
        && root.find_subcommand(topic).is_none()
    {
        return Err(word_not_built(invocation, "<topic>", DEV4).into());
    }
    let walk = cli::walk(&root, &args.words);
    let text = cli::help(&root, &walk)?;
    if invocation.json {
        return print_envelope(&invocation.verb, json!({ "text": text }));
    }
    print_text(&text);
    Ok(())
}
