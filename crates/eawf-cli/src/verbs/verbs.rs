//! `eawf verbs`: print the verb catalogue.

use super::Invocation;
use crate::catalogue::{self, Record};
use crate::cli::{print_envelope, print_text, tree};
use crate::usage::{self, Failure, UsageError};

/// Arguments of `eawf verbs`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The group whose verbs to print.
    #[arg(value_name = "group")]
    pub group: Option<String>,
    /// One verb of the group, as its words after the group name.
    #[arg(value_name = "verb")]
    pub verb: Vec<String>,
}

/// Runs `eawf verbs`: every record, the records of one group, or one
/// record, as usage lines with summaries or as one JSON document.
///
/// # Errors
///
/// Returns a usage error naming the valid values when the group or verb is
/// unknown, and the defect of a catalogue that does not serialize.
pub fn handle(args: Args, invocation: &Invocation) -> Result<(), Failure> {
    let records = catalogue::records(&tree());
    let Some(group) = args.group else {
        return print(&records, invocation);
    };
    let in_group: Vec<Record> = records
        .iter()
        .filter(|record| record.group == group)
        .cloned()
        .collect();
    if in_group.is_empty() {
        let mut groups: Vec<&str> = records.iter().map(|record| record.group.as_str()).collect();
        groups.sort_unstable();
        groups.dedup();
        return Err(UsageError {
            message: format!("{group} is not a command group"),
            entity_ref: Some(group),
            remediation: usage::valid_values(groups),
        }
        .into());
    }
    if args.verb.is_empty() {
        return print(&in_group, invocation);
    }
    let wanted = format!("{group} {}", args.verb.join(" "));
    let Some(record) = in_group.iter().find(|record| record.verb == wanted) else {
        let prefix = format!("{group} ");
        let words: Vec<&str> = in_group
            .iter()
            .filter_map(|record| record.verb.strip_prefix(&prefix))
            .collect();
        return Err(UsageError {
            message: format!("eawf {wanted} is not a verb"),
            entity_ref: Some(args.verb.join(" ")),
            remediation: if words.is_empty() {
                usage::catalogue_hint(Some(&group))
            } else {
                usage::valid_values(words)
            },
        }
        .into());
    };
    if invocation.json {
        return print_envelope(&invocation.verb, record);
    }
    print_text(&text(std::slice::from_ref(record)));
    Ok(())
}

fn print(records: &[Record], invocation: &Invocation) -> Result<(), Failure> {
    if invocation.json {
        return print_envelope(&invocation.verb, records);
    }
    print_text(&text(records));
    Ok(())
}

/// One usage line and the summary per record.
fn text(records: &[Record]) -> String {
    records
        .iter()
        .map(|record| format!("{}\n    {}\n", record.usage, record.summary))
        .collect()
}
