//! One module per command group or top-level verb: its clap arguments and
//! its handler. A verb whose handler this build does not hold parses, then
//! exits with a usage error naming the release planned to build it.

pub mod action;
pub mod ask;
pub mod batch;
pub mod cc;
pub mod config;
pub mod decision;
pub mod dispatch;
pub mod doctor;
pub mod export;
pub mod git;
pub mod help;
pub mod hook;
pub mod hub;
pub mod import;
pub mod init;
pub mod lint;
pub mod local;
pub mod mcp;
pub mod memory;
pub mod milestone;
pub mod paths;
pub mod plan;
pub mod plugin;
pub mod question;
pub mod record;
pub mod reflect;
pub mod release;
pub mod repo;
pub mod repository;
pub mod research;
pub mod rules;
pub mod run;
pub mod runtime;
pub mod schema;
pub mod session;
pub mod setup;
pub mod ship;
pub mod skill;
pub mod status;
pub mod statusline;
pub mod store;
pub mod sync;
pub mod task;
pub mod track;
pub mod ui;
pub mod validate;
#[expect(
    clippy::module_inception,
    reason = "the module of `eawf verbs` is named after its group like every other"
)]
pub mod verbs;
pub mod version;
pub mod wait;
pub mod workspace;
pub mod worktree;

use crate::usage::UsageError;

/// The release this binary is.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The release planned to build the worker, setup and runtime verbs.
pub const DEV4: &str = "0.1.0-dev.4";

/// The release planned to build the rules, memory, skill, plugin,
/// question and git verbs.
pub const DEV5: &str = "0.1.0-dev.5";

/// The release planned to build the release, console, reflect and export
/// verbs.
pub const DEV6: &str = "0.1.0-dev.6";

/// What a handler knows about the command line that reached it.
#[derive(Debug)]
pub struct Invocation {
    /// The verb's command path, such as `milestone show`.
    pub verb: String,
    /// Whether `--json` was given.
    pub json: bool,
    /// The instance `--instance` names.
    pub instance: Option<String>,
    /// The checkout `-w` names.
    pub workspace: Option<String>,
    /// Whether `--no-input` was given.
    pub no_input: bool,
}

/// Returns the usage error of a verb this build parses but does not run.
///
/// `planned` is the release planned to build the verb's handler.
pub fn not_built(invocation: &Invocation, planned: &str) -> UsageError {
    UsageError {
        message: format!("eawf {} has no handler in this build", invocation.verb),
        entity_ref: Some(invocation.verb.clone()),
        remediation: format!("not built in {VERSION}; planned for {planned}"),
    }
}

/// Returns the usage error of a flag or argument this build parses but
/// does not run, on a verb it does run.
///
/// `word` is the flag, such as `--tail`, or the argument's placeholder,
/// such as `<path>`; `planned` is the release planned to build it.
pub fn word_not_built(invocation: &Invocation, word: &str, planned: &str) -> UsageError {
    UsageError {
        message: format!(
            "eawf {} {word} has no handler in this build",
            invocation.verb
        ),
        entity_ref: Some(word.to_owned()),
        remediation: format!("not built in {VERSION}; planned for {planned}"),
    }
}
