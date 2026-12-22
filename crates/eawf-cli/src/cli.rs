//! The command tree of `eawf`: the global flags, one subcommand per group,
//! and the path from a command line to its handler, its help text or its
//! usage error.

use std::ffi::OsString;
use std::io::Write as _;
use std::process::ExitCode;

use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use eawf_model::error::{OkStatus, SuccessEnvelope, render_json};
use serde::Serialize;

use crate::catalogue;
use crate::usage::{self, Failure, UsageError};
use crate::verbs::{self, Invocation};

/// The eawf command line: every verb of the hub, the repository and the
/// host integration.
#[derive(Debug, Parser)]
#[command(name = "eawf", version)]
pub struct Cli {
    /// Print one JSON document on stdout.
    #[arg(long, global = true)]
    pub json: bool,
    /// Print no colour and open no terminal interface.
    #[arg(long, global = true)]
    pub plain: bool,
    /// Never prompt; a verb that needs an answer exits 6.
    #[arg(long, global = true)]
    pub no_input: bool,
    /// Address the checkout at this directory instead of the current one.
    #[arg(short = 'w', long, global = true, value_name = "dir")]
    pub workspace: Option<String>,
    /// Select the eawf instance by name.
    #[arg(long, global = true, value_name = "name")]
    pub instance: Option<String>,
    /// Print no routing notice on stderr.
    #[arg(long, global = true)]
    pub quiet: bool,
    /// The group or top-level verb.
    #[command(subcommand)]
    pub command: Command,
}

/// The groups and top-level verbs, ordered by topic: lifecycle, runs,
/// questions, hub, repository, configuration, rules and memory, ship and
/// release, status line and hooks, tooling. Help and the catalogue list
/// verbs in this order.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create, show, list, edit and purge Milestones.
    #[command(subcommand)]
    Milestone(verbs::milestone::Command),
    /// Submit, approve, apply, show and list PlanRevisions.
    #[command(subcommand)]
    Plan(verbs::plan::Command),
    /// Create, show, list, edit, squash, rebind and integrate Batches.
    #[command(subcommand)]
    Batch(verbs::batch::Command),
    /// Create, show, list, edit and prove Tasks.
    #[command(subcommand)]
    Task(verbs::task::Command),
    /// Create, show, list and edit Tracks.
    #[command(subcommand)]
    Track(verbs::track::Command),
    /// Show and list Decisions.
    #[command(subcommand)]
    Decision(verbs::decision::Command),
    /// Show and list actions.
    #[command(subcommand)]
    Action(verbs::action::Command),
    /// Append records and evidence.
    #[command(subcommand)]
    Record(verbs::record::Command),
    /// Create repository records.
    #[command(subcommand)]
    Repository(verbs::repository::Command),
    /// Print the repository's status.
    Status(verbs::status::Args),
    /// Validate the repository's state.
    Validate(verbs::validate::Args),
    /// Create, show, list, edit, cancel, dispatch and report Runs.
    #[command(subcommand)]
    Run(verbs::run::Command),
    /// Wait until a job, question set or Run is done, or until attention.
    Wait(verbs::wait::Args),
    /// Ask for the next Task to dispatch.
    #[command(subcommand)]
    Dispatch(verbs::dispatch::Command),
    /// Open a question set read from a payload file.
    Ask(verbs::ask::Args),
    /// Show, list and reply to questions.
    #[command(subcommand)]
    Question(verbs::question::Command),
    /// Serve the eawf_ask tool over stdio.
    Mcp(verbs::mcp::Args),
    /// Install, run, inspect and stop the hub.
    #[command(subcommand)]
    Hub(verbs::hub::Command),
    /// Set up this machine for eawf.
    Setup(verbs::setup::Args),
    /// Register this repository with the hub.
    Init(verbs::init::Args),
    /// Add, move, remove, prune, hand over and list repositories.
    #[command(subcommand)]
    Repo(verbs::repo::Command),
    /// Add, show, list and change workspaces.
    #[command(subcommand)]
    Workspace(verbs::workspace::Command),
    /// Create, list, land, adopt, resolve and reap worktrees.
    #[command(subcommand)]
    Worktree(verbs::worktree::Command),
    /// Upgrade the store format and redact stored content.
    #[command(subcommand)]
    Store(verbs::store::Command),
    /// Import an eawf 0.7 repository, shadow tree or bundle.
    Import(verbs::import::Args),
    /// Export the local log to a file.
    Export(verbs::export::Args),
    /// Print the machine-local paths.
    #[command(subcommand)]
    Paths(verbs::paths::Command),
    /// Reap and tidy machine-local files.
    #[command(subcommand)]
    Local(verbs::local::Command),
    /// Bind a host session to a Task.
    #[command(subcommand)]
    Session(verbs::session::Command),
    /// Commit, cherry-pick and push through eawf's checks.
    #[command(subcommand)]
    Git(verbs::git::Command),
    /// Read, change and check the layered configuration.
    #[command(subcommand)]
    Config(verbs::config::Command),
    /// List, show, change and check rules.
    #[command(subcommand)]
    Rules(verbs::rules::Command),
    /// List, show, change, review and import memory notes.
    #[command(subcommand)]
    Memory(verbs::memory::Command),
    /// Open, check and accept a Milestone pull request.
    #[command(subcommand)]
    Ship(verbs::ship::Command),
    /// Release a version, or resume its stopped release step.
    Release(verbs::release::Args),
    /// Render the Claude Code status line.
    #[command(subcommand)]
    Cc(verbs::cc::Command),
    /// Install, check and explain the status line.
    #[command(subcommand)]
    Statusline(verbs::statusline::Command),
    /// Serve installed hook entries and acknowledge hook health rows.
    #[command(subcommand)]
    Hook(verbs::hook::Command),
    /// Open the console.
    Ui(verbs::ui::Args),
    /// Render the repository's agent and host files.
    Sync(verbs::sync::Args),
    /// Run the doctor checks.
    Doctor(verbs::doctor::Args),
    /// Run, show, export and prune reflect reports, and manage prices.
    #[command(subcommand)]
    Reflect(verbs::reflect::Command),
    /// Check research briefs.
    #[command(subcommand)]
    Research(verbs::research::Command),
    /// Run the repository lints.
    Lint(verbs::lint::Args),
    /// Install, check, package and sync the host plugins.
    #[command(subcommand)]
    Plugin(verbs::plugin::Command),
    /// List skills and check skill reports.
    #[command(subcommand)]
    Skill(verbs::skill::Command),
    /// Certify the installed runtime harnesses.
    #[command(subcommand)]
    Runtime(verbs::runtime::Command),
    /// Print the JSON Schema of a request or result type.
    #[command(subcommand)]
    Schema(verbs::schema::Command),
    /// Print the verb catalogue.
    Verbs(verbs::verbs::Args),
    /// Print the help text of a group or verb.
    Help(verbs::help::Args),
    /// Print the eawf version.
    Version(verbs::version::Args),
}

/// Returns the command tree every parse, help text and catalogue record
/// reads. `help` is a verb of its own, so clap's help subcommand is off
/// at every level.
pub fn tree() -> clap::Command {
    fn settle(command: clap::Command) -> clap::Command {
        command
            .disable_help_subcommand(true)
            .mut_subcommands(settle)
    }
    settle(Cli::command())
}

/// The global flags that take a value, which the word scan steps over.
const VALUE_GLOBALS: [&str; 3] = ["-w", "--workspace", "--instance"];

/// The global flags without a value, and the help flags.
const SWITCH_GLOBALS: [&str; 6] = ["--json", "--plain", "--no-input", "--quiet", "--help", "-h"];

/// What the command line says before clap reads it.
#[derive(Debug, Default)]
struct Scan {
    /// The leading words: the command path and any operands after it, up
    /// to the first flag that is not global.
    words: Vec<String>,
    /// `--json` appears before `--`.
    json: bool,
    /// `--help` or `-h` appears before `--`.
    help: bool,
}

fn scan(args: &[String]) -> Scan {
    let mut result = Scan::default();
    let mut leading = true;
    let mut tokens = args.iter();
    while let Some(token) = tokens.next() {
        let token = token.as_str();
        if token == "--" {
            break;
        }
        if token == "--json" {
            result.json = true;
        }
        if token == "--help" || token == "-h" {
            result.help = true;
        }
        if !leading {
            continue;
        }
        let global_switch = SWITCH_GLOBALS.contains(&token)
            || token.starts_with("--workspace=")
            || token.starts_with("--instance=");
        if VALUE_GLOBALS.contains(&token) {
            tokens.next();
        } else if !token.starts_with('-') {
            result.words.push(token.to_owned());
        } else if !global_switch {
            leading = false;
        }
    }
    result
}

/// Where the leading words lead in the command tree.
pub struct Walk<'a> {
    /// The words that name commands, in order.
    pub path: Vec<String>,
    /// The deepest command they name.
    pub command: &'a clap::Command,
    /// The word a group does not know, if the walk stopped at one.
    pub unknown: Option<String>,
}

/// Follows `words` down `root` as far as they name subcommands.
pub fn walk<'a>(root: &'a clap::Command, words: &[String]) -> Walk<'a> {
    let mut command = root;
    let mut path = Vec::new();
    let mut unknown = None;
    for word in words {
        if let Some(sub) = command.find_subcommand(word) {
            command = sub;
            path.push(word.clone());
        } else {
            if command.has_subcommands() && command.is_subcommand_required_set() {
                unknown = Some(word.clone());
            }
            break;
        }
    }
    Walk {
        path,
        command,
        unknown,
    }
}

/// Runs one command line, `argv` holding the program name first, and
/// returns the status to exit with.
pub fn run(argv: Vec<OsString>) -> ExitCode {
    let args: Vec<String> = argv
        .iter()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    let scan = scan(&args);
    let root = tree();
    let walk = walk(&root, &scan.words);
    if let Some((verb, error)) = usage::legacy_verb(&scan.words, walk.path.len()) {
        return Failure::from(error).print(&verb, scan.json);
    }
    if scan.help {
        return match help(&root, &walk) {
            Ok(text) => {
                print_text(&text);
                ExitCode::SUCCESS
            }
            Err(error) => Failure::from(error).print(&operation(&walk), scan.json),
        };
    }
    let matches = match root.clone().try_get_matches_from(&argv) {
        Ok(matches) => matches,
        Err(error) if error.kind() == clap::error::ErrorKind::DisplayVersion => {
            print_text(&format!("eawf {}\n", verbs::VERSION));
            return ExitCode::SUCCESS;
        }
        Err(error) => {
            let error = usage::from_clap(&error, &walk.path);
            return Failure::from(error).print(&operation(&walk), scan.json);
        }
    };
    let verb = verb_path(&matches);
    let cli = match Cli::from_arg_matches(&matches) {
        Ok(cli) => cli,
        Err(error) => {
            let error = usage::from_clap(&error, &walk.path);
            return Failure::from(error).print(&verb, scan.json);
        }
    };
    if let Some(status) = crate::route::route(&argv, &cli, &verb) {
        return status;
    }
    let invocation = Invocation {
        verb,
        json: cli.json,
        instance: cli.instance,
        workspace: cli.workspace,
        no_input: cli.no_input,
    };
    match dispatch(cli.command, &invocation) {
        Ok(()) => ExitCode::SUCCESS,
        Err(failure) => failure.print(&invocation.verb, invocation.json),
    }
}

/// Returns the command path the envelope of a refused command line names:
/// the words the tree knows, and the unknown word after them.
fn operation(walk: &Walk<'_>) -> String {
    walk.path
        .iter()
        .chain(&walk.unknown)
        .cloned()
        .collect::<Vec<_>>()
        .join(" ")
}

fn verb_path(matches: &clap::ArgMatches) -> String {
    let mut words = Vec::new();
    let mut current = matches;
    while let Some((name, sub)) = current.subcommand() {
        words.push(name.to_owned());
        current = sub;
    }
    words.join(" ")
}

/// Returns the help text of the node a walk reached, or the usage error
/// of a word no group knows.
///
/// # Errors
///
/// Returns an unknown-command usage error when the walk stopped at a word
/// its group does not know.
pub fn help(root: &clap::Command, walk: &Walk<'_>) -> Result<String, UsageError> {
    if let Some(word) = &walk.unknown {
        let mut words = walk.path.clone();
        words.push(word.clone());
        return Err(UsageError {
            message: format!("unknown command: {}", words.join(" ")),
            entity_ref: Some(word.clone()),
            remediation: usage::catalogue_hint(walk.path.first().map(String::as_str)),
        });
    }
    Ok(catalogue::help(root, &walk.path, walk.command))
}

/// Prints `text` on stdout as it is.
pub fn print_text(text: &str) {
    // A closed stdout, such as a pipe to `head`, ends the output early.
    let _ = std::io::stdout().write_all(text.as_bytes());
}

/// Prints the success envelope of `result` as one JSON document.
///
/// # Errors
///
/// Returns a defect when the result does not serialize.
pub fn print_envelope<T: Serialize>(operation: &str, result: T) -> Result<(), Failure> {
    let envelope = SuccessEnvelope {
        status: OkStatus::Ok,
        operation: operation.to_owned(),
        result,
    };
    let text = render_json(&envelope).map_err(|error| Failure::Defect(error.to_string()))?;
    print_text(&format!("{text}\n"));
    Ok(())
}

fn dispatch(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Milestone(command) => verbs::milestone::handle(command, invocation),
        Command::Plan(command) => verbs::plan::handle(command, invocation),
        Command::Batch(command) => verbs::batch::handle(command, invocation),
        Command::Task(command) => verbs::task::handle(command, invocation),
        Command::Track(command) => verbs::track::handle(command, invocation),
        Command::Decision(command) => verbs::decision::handle(command, invocation),
        Command::Action(command) => verbs::action::handle(command, invocation),
        Command::Record(command) => verbs::record::handle(command, invocation),
        Command::Repository(command) => verbs::repository::handle(command, invocation),
        Command::Status(args) => verbs::status::handle(args, invocation),
        Command::Validate(args) => verbs::validate::handle(args, invocation),
        Command::Run(command) => verbs::run::handle(command, invocation),
        Command::Wait(args) => verbs::wait::handle(args, invocation),
        Command::Dispatch(command) => verbs::dispatch::handle(command, invocation),
        Command::Ask(args) => verbs::ask::handle(args, invocation),
        Command::Question(command) => verbs::question::handle(command, invocation),
        Command::Mcp(args) => verbs::mcp::handle(args, invocation),
        Command::Hub(command) => verbs::hub::handle(command, invocation),
        Command::Setup(args) => verbs::setup::handle(args, invocation),
        Command::Init(args) => verbs::init::handle(args, invocation),
        Command::Repo(command) => verbs::repo::handle(command, invocation),
        Command::Workspace(command) => verbs::workspace::handle(command, invocation),
        Command::Worktree(command) => verbs::worktree::handle(command, invocation),
        Command::Store(command) => verbs::store::handle(command, invocation),
        Command::Import(args) => verbs::import::handle(args, invocation),
        Command::Export(args) => verbs::export::handle(args, invocation),
        Command::Paths(command) => verbs::paths::handle(command, invocation),
        Command::Local(command) => verbs::local::handle(command, invocation),
        Command::Session(command) => verbs::session::handle(command, invocation),
        Command::Git(command) => verbs::git::handle(command, invocation),
        Command::Config(command) => verbs::config::handle(command, invocation),
        Command::Rules(command) => verbs::rules::handle(command, invocation),
        Command::Memory(command) => verbs::memory::handle(command, invocation),
        Command::Ship(command) => verbs::ship::handle(command, invocation),
        Command::Release(args) => verbs::release::handle(args, invocation),
        Command::Cc(command) => verbs::cc::handle(command, invocation),
        Command::Statusline(command) => verbs::statusline::handle(command, invocation),
        Command::Hook(command) => verbs::hook::handle(command, invocation),
        Command::Ui(args) => verbs::ui::handle(args, invocation),
        Command::Sync(args) => verbs::sync::handle(args, invocation),
        Command::Doctor(args) => verbs::doctor::handle(args, invocation),
        Command::Reflect(command) => verbs::reflect::handle(command, invocation),
        Command::Research(command) => verbs::research::handle(command, invocation),
        Command::Lint(args) => verbs::lint::handle(args, invocation),
        Command::Plugin(command) => verbs::plugin::handle(command, invocation),
        Command::Skill(command) => verbs::skill::handle(command, invocation),
        Command::Runtime(command) => verbs::runtime::handle(command, invocation),
        Command::Schema(command) => verbs::schema::handle(command, invocation),
        Command::Verbs(args) => verbs::verbs::handle(args, invocation),
        Command::Help(args) => verbs::help::handle(args, invocation),
        Command::Version(args) => verbs::version::handle(args, invocation),
    }
}

#[cfg(test)]
mod tests {
    use super::{scan, tree, walk};

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    #[test]
    fn scan_steps_over_global_flags_and_stops_at_the_first_verb_flag() {
        let found = scan(&words(&[
            "--json", "-w", "main", "task", "--quiet", "show", "ABC-0001", "--to", "x", "more",
        ]));
        assert_eq!(found.words, ["task", "show", "ABC-0001"]);
        assert!(found.json);
        assert!(!found.help);
    }

    #[test]
    fn scan_reads_no_flag_after_the_double_dash() {
        let found = scan(&words(&["hook", "run", "--", "--json", "--help"]));
        assert_eq!(found.words, ["hook", "run"]);
        assert!(!found.json && !found.help);
        assert!(scan(&[]).words.is_empty());
    }

    #[test]
    fn walk_stops_at_a_word_a_group_does_not_know() {
        let root = tree();
        let found = walk(&root, &words(&["workspace", "member", "add", "extra"]));
        assert_eq!(found.path, ["workspace", "member", "add"]);
        assert_eq!(found.unknown, None);
        let found = walk(&root, &words(&["milestone", "open-review"]));
        assert_eq!(found.path, ["milestone"]);
        assert_eq!(found.unknown.as_deref(), Some("open-review"));
        let found = walk(&root, &words(&["release", "notes"]));
        assert_eq!(found.path, ["release"]);
        assert_eq!(found.unknown, None, "release takes a version");
    }
}
