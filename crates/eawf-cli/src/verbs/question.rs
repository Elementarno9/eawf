//! `eawf question`: show, list and reply to questions.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use eawf_cli::decode::Answer;
use eawf_jail::credential::ClaudeToken;
use eawf_model::error::{OkStatus, SuccessEnvelope, render_json};
use eawf_model::question::{Channel, Gate, Question, ResolvedBy};
use eawf_model::question_read::{
    OpenedSet, QuestionAnswer, QuestionAnswerParams, QuestionReadParams, QuestionView, Render,
};
use serde_json::json;

use super::{DEV8, Invocation, VERSION, setup, word_not_built};
use crate::cli::{print_envelope, print_text};
use crate::hub_call::{self, Hub, Retry};
use crate::usage::{Failure, UsageError};

/// The option of the login question that needs a saved Claude token.
const SUBSCRIPTION: &str = "subscription";

/// What the reply says when the plan login is picked with no usable token.
const NO_TOKEN: &str = "no usable Claude token is saved, so Claude workers cannot start yet: make one with claude setup-token and save it with eawf setup --claude-token";

/// The verbs of `eawf question`.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Print a question set or one question.
    Show(Show),
    /// List the open questions.
    List,
    /// Answer the login question; for the operator, in their own terminal.
    Reply(Reply),
}

/// Arguments of `eawf question show`.
#[derive(Debug, Args)]
pub struct Show {
    /// The question set's or question's key.
    #[arg(value_name = "QSET or ACT")]
    pub key: String,

    /// The rendering to print.
    #[arg(long, value_name = "FORMAT", value_parser = ["text", "json", "md", "html", "claude-ask", "mcp-form"])]
    pub render: Option<String>,

    /// Print why each question is asked.
    #[arg(long)]
    pub explain: bool,

    /// Write to this file instead of stdout.
    #[arg(long, value_name = "path")]
    pub out: Option<PathBuf>,
}

/// Arguments of `eawf question reply`.
#[derive(Debug, Args)]
pub struct Reply {
    /// The question set's or question's key.
    #[arg(value_name = "QSET or ACT")]
    pub key: String,

    /// The option to pick.
    #[arg(long, value_name = "OPTION")]
    pub pick: Option<String>,

    /// A custom option to add.
    #[arg(long, value_name = "TEXT")]
    pub add: Option<String>,

    /// A free note to attach.
    #[arg(long, value_name = "TEXT")]
    pub note: Option<String>,

    /// Pick every recommended option; the login question stays open.
    #[arg(long)]
    pub all_recommended: bool,

    /// An option the bulk pick leaves out.
    #[arg(long, value_name = "OPTION")]
    pub except: Option<String>,

    /// The set revision the answer is for.
    #[arg(long, value_name = "N")]
    pub rev: Option<String>,

    #[command(flatten)]
    pub retry: Retry,
}

/// Runs `eawf question` and its verbs: `show` and `list` send
/// `question.read`, `reply` sends `question.answer`.
///
/// # Errors
///
/// Returns the failures of the hub call, a defect when the `--out` file
/// cannot be written, and the failures of [`reply`].
pub fn handle(command: Command, invocation: &Invocation) -> Result<(), Failure> {
    match command {
        Command::Show(args) => show(args, invocation),
        Command::List => {
            let repo = hub_call::repository(invocation)?;
            let params = QuestionReadParams {
                cwd: repo.main_root,
                key: None,
                status: None,
                render: Render::default(),
                explain: false,
            };
            Hub::connect(invocation)?.finish("question.read", &params, hub_call::question_text)
        }
        Command::Reply(args) => reply(args, invocation),
    }
}

/// Runs `eawf question show`, printing on stdout or into the `--out` file.
fn show(args: Show, invocation: &Invocation) -> Result<(), Failure> {
    // clap admits only the values of the closed set, each a `Render` name.
    let render = match args.render {
        Some(name) => serde_json::from_value(json!(name))
            .map_err(|error| Failure::Defect(format!("render {name}: {error}")))?,
        None => Render::default(),
    };
    let repo = hub_call::repository(invocation)?;
    let params = QuestionReadParams {
        cwd: repo.main_root,
        key: Some(args.key),
        status: None,
        render,
        explain: args.explain,
    };
    let mut hub = Hub::connect(invocation)?;
    let Some(out) = args.out else {
        return hub.finish("question.read", &params, hub_call::question_text);
    };
    let answer = hub.ask("question.read", &params)?;
    let defect = |error: std::io::Error| Failure::Defect(format!("{}: {error}", out.display()));
    let mut file = File::create(&out).map_err(defect)?;
    if invocation.json {
        let envelope = SuccessEnvelope {
            status: OkStatus::Ok,
            operation: invocation.verb.clone(),
            result: &answer,
        };
        let text = render_json(&envelope).map_err(|error| Failure::Defect(error.to_string()))?;
        writeln!(file, "{text}").map_err(defect)?;
        print_envelope(&invocation.verb, json!({ "out": out }))
    } else {
        hub_call::question_text(&answer, &mut file).map_err(defect)?;
        print_text(&format!("wrote {}\n", out.display()));
        Ok(())
    }
}

/// Runs `eawf question reply`: reads the question for its revision, then
/// answers it. Before anything is read, an agent session is refused: the
/// answer is the operator's.
///
/// # Errors
///
/// Returns the usage error of `--add` and `--except`, which this build does
/// not run, of a reply with neither `--pick` nor `--all-recommended`, of a
/// `--rev` that is no revision, and of a question other than the login
/// question; the refusal of an agent session with exit 2; and the failures
/// of the hub calls.
fn reply(args: Reply, invocation: &Invocation) -> Result<(), Failure> {
    let unbuilt = [
        (args.add.is_some(), "--add"),
        (args.except.is_some(), "--except"),
    ];
    if let Some((_, flag)) = unbuilt.iter().find(|(given, _)| *given) {
        return Err(word_not_built(invocation, flag, DEV8).into());
    }
    setup::operator_only(
        invocation,
        "answer a question",
        &args.key,
        &format!(
            "run eawf question reply {} in your own terminal, with --pick and the option you choose",
            args.key
        ),
    )?;
    if args.pick.is_none() && (!args.all_recommended || args.note.is_some()) {
        return Err(UsageError {
            message: format!("the reply to {} picks no option", args.key),
            entity_ref: Some(args.key.clone()),
            remediation: format!(
                "add --pick and the option you choose; eawf question show {} lists the options",
                args.key
            ),
        }
        .into());
    }
    let given = args.rev.as_deref().map(revision).transpose()?;
    let repo = hub_call::repository(invocation)?;
    let mut hub = Hub::connect(invocation)?;
    let read = QuestionReadParams {
        cwd: repo.main_root.clone(),
        key: Some(args.key.clone()),
        status: None,
        render: Render::default(),
        explain: false,
    };
    let view = hub.ask("question.read", &read)?;
    let (opened, question) = login_question(&view, &args.key)?;
    let picked = |value: String| BTreeMap::from([(question.key.clone(), value)]);
    let note = (args.pick.as_deref() == Some(SUBSCRIPTION) && !token_saved(invocation)?)
        .then_some(NO_TOKEN);
    let request = QuestionAnswerParams {
        cwd: repo.main_root,
        key: args.key,
        option_ids: args
            .pick
            .map(|option| BTreeMap::from([(question.key.clone(), vec![option])]))
            .unwrap_or_default(),
        added_options: BTreeMap::new(),
        note: args.note.map(picked).unwrap_or_default(),
        all_recommended: args.all_recommended,
        except: Vec::new(),
        channel: Channel::Cli,
        expected_revision: given.unwrap_or(opened.set.revision),
        idempotency_key: hub_call::idempotency_key(invocation, args.retry.idempotency_key),
    };
    hub.finish("question.answer", &request, |answer, out| {
        answer_text(answer, question, note, out)
    })?;
    if let (true, Some(note)) = (invocation.json, note) {
        // Stdout holds the one JSON document.
        let _ = writeln!(io::stderr(), "eawf: {note}");
    }
    Ok(())
}

/// Parses the value of `--rev`.
///
/// # Errors
///
/// Returns a usage error for text that is no whole number from 1.
fn revision(text: &str) -> Result<NonZeroU32, Failure> {
    text.parse().map_err(|_| {
        UsageError {
            message: format!("--rev {text} is not a revision"),
            entity_ref: Some("--rev".to_owned()),
            remediation: "give a whole number from 1, or leave --rev out".to_owned(),
        }
        .into()
    })
}

/// Returns the login question that `key` names in `view`, the hub's answer
/// for it, with its set.
///
/// # Errors
///
/// Returns the usage error of any other question, whose answer this build
/// does not hold, and of a set of more than one question.
fn login_question<'v>(
    view: &'v Answer,
    key: &str,
) -> Result<(&'v OpenedSet, &'v Question), Failure> {
    let Answer::Question(QuestionView::Set(opened)) = view else {
        return Err(other_question(key));
    };
    let mut named = opened
        .questions
        .iter()
        .filter(|question| opened.set.key.as_str() == key || question.key.as_str() == key);
    match (named.next(), named.next()) {
        (Some(question), None) if question.gate == Gate::Login => Ok((opened, question)),
        (Some(_), Some(_)) => Err(UsageError {
            message: format!("{key} holds more than one question"),
            entity_ref: Some(key.to_owned()),
            remediation: format!(
                "reply to one by its ACT key; eawf question show {key} lists them"
            ),
        }
        .into()),
        _ => Err(other_question(key)),
    }
}

/// The usage error of a reply to a question other than the login question.
fn other_question(key: &str) -> Failure {
    UsageError {
        message: format!("{key} is not the login question, the only one eawf answers"),
        entity_ref: Some(key.to_owned()),
        remediation: format!("not built in {VERSION}; planned for {DEV8}"),
    }
    .into()
}

/// Whether the selected instance holds a Claude token a worker can use, by
/// its form alone.
///
/// # Errors
///
/// Returns the failures of [`hub_call::instance`].
fn token_saved(invocation: &Invocation) -> Result<bool, Failure> {
    let (_, roots) = hub_call::instance(invocation)?;
    Ok(ClaudeToken::read(&roots.claude_token).is_ok())
}

/// Renders the answer to a reply to `question`: what was sealed, or that
/// the question stays open, then `note`.
fn answer_text(
    answer: &Answer,
    question: &Question,
    note: Option<&str>,
    out: &mut dyn Write,
) -> io::Result<()> {
    let answered: QuestionAnswer = serde_json::to_value(answer)
        .and_then(serde_json::from_value)
        .map_err(io::Error::other)?;
    let Some(sealed) = answered.resolutions.first() else {
        writeln!(out, "{} stays open: only a pick answers it", question.key)?;
        writeln!(out, "next, one of:")?;
        return hub_call::reply_commands(question, out);
    };
    let by = match &sealed.by {
        ResolvedBy::Operator(operator) => operator.as_str(),
        ResolvedBy::Policy { principal, .. } | ResolvedBy::WindowDefault { principal, .. } => {
            principal
        }
    };
    let picked = sealed.option_ids.join(", ");
    let replayed = if answered.replayed { " (replayed)" } else { "" };
    writeln!(out, "{} sealed: {picked} by {by}{replayed}", question.key)?;
    // The setting may have changed since the answer a replay repeats.
    if !answered.replayed {
        writeln!(out, "accounts.claude.auth is {picked} in your user file")?;
    }
    if let Some(note) = note {
        writeln!(out, "note: {note}")?;
    }
    Ok(())
}
