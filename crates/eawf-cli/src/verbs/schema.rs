//! `eawf schema`: print the JSON Schema of a request or result type.

use clap::{Args, Subcommand};
use eawf_model::schema;

use super::{DEV5, Invocation, word_not_built};
use crate::cli::{print_envelope, print_text};
use crate::usage::{self, Failure, UsageError};

/// The verbs of `eawf schema`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print the JSON Schema of one type, or list the type names.
    Dump(Dump),
}

/// Arguments of `eawf schema dump`.
#[derive(Debug, Args)]
pub struct Dump {
    /// The type name, such as SubmitPlanParams; every name is listed when none is given.
    #[arg(value_name = "Type")]
    pub type_name: Option<String>,

    /// Print the schemas alone, without the type names.
    #[arg(long)]
    pub schema_only: bool,
}

/// Runs `eawf schema dump`: prints the compiled schema of one type on
/// stdout, or the type names, and writes no file.
///
/// # Errors
///
/// Returns a usage error naming the valid type names when the type is not
/// one of them, the usage error of `--schema-only`, which this release
/// does not build, and the defect of a list that does not serialize.
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    let Command::Dump(args) = command;
    if args.schema_only {
        return Err(word_not_built(invocation, "--schema-only", DEV5).into());
    }
    let mut schemas = schema::schemas();
    let Some(name) = args.type_name else {
        let names: Vec<&str> = schemas.keys().copied().collect();
        if invocation.json {
            return print_envelope(&invocation.verb, names);
        }
        print_text(
            &names
                .iter()
                .map(|name| format!("{name}\n"))
                .collect::<String>(),
        );
        return Ok(());
    };
    let Some(found) = schemas.remove(name.as_str()) else {
        return Err(UsageError {
            message: format!("{name} is not a type with a schema"),
            entity_ref: Some(name),
            remediation: usage::valid_values(schemas.keys().copied()),
        }
        .into());
    };
    print_text(&schema::render(&found));
    Ok(())
}
