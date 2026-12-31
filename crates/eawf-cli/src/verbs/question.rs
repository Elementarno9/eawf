//! `eawf question`: show, list and reply to questions.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use eawf_cli::decode::Answer;
use eawf_jail::credential::ClaudeToken;
use eawf_model::error::{ErrorCode, OkStatus, SuccessEnvelope, render_json};
use eawf_model::question::{
    Channel, DisplayBlock, Gate, OnSeal, OptionEffect, Question, QuestionOption, QuestionStatus,
    ResolvedBy, Select,
};
use eawf_model::question_read::{
    OpenedSet, QuestionAnswer, QuestionAnswerParams, QuestionReadParams, QuestionView, Render,
};
use serde_json::{Value, json};

use super::{DEV7, DEV8, Invocation, setup, word_not_built};
use crate::cli::{print_envelope, print_text};
use crate::hub_call::{self, Hub, Retry, plain};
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
    /// Answer a question; for the operator, in their own terminal.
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

    /// The option to pick; repeat it for a question that takes several.
    #[arg(long, value_name = "OPTION")]
    pub pick: Vec<String>,

    /// A custom option to add.
    #[arg(long, value_name = "TEXT")]
    pub add: Option<String>,

    /// A free note to attach.
    #[arg(long, value_name = "TEXT")]
    pub note: Option<String>,

    /// Pick the recommended options of every question a bulk answer may cover; an approval and the login question stay open.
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
            Hub::connect(invocation)?.finish("question.read", &params, list_text)
        }
        Command::Reply(args) => reply(args, invocation),
    }
}

/// Runs `eawf question show`, printing on stdout or into the `--out` file.
///
/// # Errors
///
/// Returns the usage error of a rendering this build does not make, the
/// failures of the hub call and a defect when the file cannot be written.
fn show(args: Show, invocation: &Invocation) -> Result<(), Failure> {
    // clap admits only the values of the closed set, each a `Render` name.
    let render = match &args.render {
        Some(name) => serde_json::from_value(json!(name))
            .map_err(|error| Failure::Defect(format!("render {name}: {error}")))?,
        None => Render::Text,
    };
    if !matches!(render, Render::Text | Render::Json) {
        let word = format!("--render {}", args.render.as_deref().unwrap_or_default());
        let planned = if render == Render::Md { DEV8 } else { DEV7 };
        return Err(word_not_built(invocation, &word, planned).into());
    }
    let repo = hub_call::repository(invocation)?;
    let params = QuestionReadParams {
        cwd: repo.main_root,
        key: Some(args.key.clone()),
        status: None,
        render,
        explain: args.explain,
    };
    let answer = Hub::connect(invocation)?.ask("question.read", &params)?;
    let text = if invocation.json {
        let envelope = SuccessEnvelope {
            status: OkStatus::Ok,
            operation: invocation.verb.clone(),
            result: &answer,
        };
        render_json(&envelope).map(|text| format!("{text}\n"))
    } else if render == Render::Json {
        render_json(&answer).map(|text| format!("{text}\n"))
    } else {
        Ok(
            hub_call::rendered(|out| view_text(&answer, &args.key, args.explain, out))
                .map_err(|error| Failure::Defect(error.to_string()))?,
        )
    }
    .map_err(|error| Failure::Defect(error.to_string()))?;
    let Some(out) = args.out else {
        print_text(&text);
        return Ok(());
    };
    fs::write(&out, text)
        .map_err(|error| Failure::Defect(format!("{}: {error}", out.display())))?;
    if invocation.json {
        print_envelope(&invocation.verb, json!({ "out": out }))
    } else {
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
/// Returns the refusal of an agent session with exit 2, whatever else the
/// command line holds; the usage error of `--add` and `--except`, which this
/// build does not run, of a reply with neither `--pick` nor
/// `--all-recommended`, of a `--rev` that is no revision, of a pick or a note
/// for a set of several questions and of an imported question; the refusal of
/// a bulk reply to questions that are all answered, exit 3; and the failures
/// of the hub calls.
fn reply(args: Reply, invocation: &Invocation) -> Result<(), Failure> {
    setup::operator_only(
        invocation,
        "answer a question",
        &args.key,
        &format!(
            "run eawf question reply {} in your own terminal, with --pick and the option you choose",
            args.key
        ),
    )?;
    let unbuilt = [
        (args.add.is_some(), "--add"),
        (args.except.is_some(), "--except"),
    ];
    if let Some((_, flag)) = unbuilt.iter().find(|(given, _)| *given) {
        return Err(word_not_built(invocation, flag, DEV8).into());
    }
    if args.pick.is_empty() && !args.all_recommended {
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
    let Answer::Question(QuestionView::Set(before)) =
        hub.ask("question.read", &read_params(&repo.main_root, &args.key))?
    else {
        return Err(imported(&args.key));
    };
    let named: Vec<&Question> = named(&before, &args.key).collect();
    if !args.pick.is_empty() || args.note.is_some() {
        one_named(&args.key, &named)?;
    }
    // A pick or a note is only sent for the one question named.
    let first = named.first().map(|question| question.key.clone());
    let login = named.iter().any(|question| question.gate == Gate::Login);
    let token_note =
        (login && args.pick.iter().any(|id| id == SUBSCRIPTION) && !token_saved(invocation)?)
            .then_some(NO_TOKEN);
    let request = QuestionAnswerParams {
        cwd: repo.main_root,
        key: args.key.clone(),
        option_ids: first
            .clone()
            .filter(|_| !args.pick.is_empty())
            .map(|key| BTreeMap::from([(key, args.pick)]))
            .unwrap_or_default(),
        added_options: BTreeMap::new(),
        note: first
            .zip(args.note)
            .map(|answer| BTreeMap::from([answer]))
            .unwrap_or_default(),
        all_recommended: args.all_recommended,
        except: Vec::new(),
        channel: Channel::Cli,
        expected_revision: given.unwrap_or(before.set.revision),
        idempotency_key: hub_call::idempotency_key(invocation, args.retry.idempotency_key),
    };
    let answer = hub.ask("question.answer", &request)?;
    let answered: QuestionAnswer = serde_json::to_value(&answer)
        .and_then(serde_json::from_value)
        .map_err(|error| Failure::Defect(format!("question.answer: {error}")))?;
    if answered.resolutions.is_empty()
        && named
            .iter()
            .all(|question| question.status != QuestionStatus::Waiting)
    {
        return Err(all_settled(invocation, &args.key, &named));
    }
    hub_call::print_answer(invocation, &answer, |out| {
        if answered.resolutions.is_empty() {
            return left_open_text(&named, out);
        }
        let after = opened(&mut hub, &request.cwd, answered.set_key.as_str());
        match after {
            Some(after) => answer_text(&mut hub, &request.cwd, &answered, &after, out)?,
            None => bare_text(&answered, &named, out)?,
        }
        token_note.map_or(Ok(()), |note| writeln!(out, "note: {note}"))
    })?;
    if let (true, Some(note)) = (invocation.json, token_note) {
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

/// The request that reads the question or question set `key` of the
/// repository at `main_root`.
fn read_params(main_root: &Path, key: &str) -> QuestionReadParams {
    QuestionReadParams {
        cwd: main_root.to_path_buf(),
        key: Some(key.to_owned()),
        status: None,
        render: Render::Text,
        explain: false,
    }
}

/// Reads the set that `key` names or that holds the question `key`, for a
/// verb that tells more about a mutation that is done; `None` when it cannot
/// be read.
pub(super) fn opened(hub: &mut Hub<'_>, main_root: &Path, key: &str) -> Option<OpenedSet> {
    let answer = hub.look("question.read", &read_params(main_root, key))?;
    if let Answer::Question(QuestionView::Set(opened)) = answer {
        Some(*opened)
    } else {
        None
    }
}

/// The questions of `opened` that `key` names: all of them for the key of
/// the set, else the one of that key.
fn named<'v>(opened: &'v OpenedSet, key: &str) -> impl Iterator<Item = &'v Question> {
    opened
        .questions
        .iter()
        .filter(move |question| opened.set.key.as_str() == key || question.key.as_str() == key)
}

/// Accepts `named`, the questions `key` names, when it is one question.
///
/// # Errors
///
/// Returns a usage error for a set of several.
fn one_named(key: &str, named: &[&Question]) -> Result<(), Failure> {
    if named.len() <= 1 {
        return Ok(());
    }
    Err(UsageError {
        message: format!(
            "{key} holds {} questions, and --pick and --note answer one",
            named.len()
        ),
        entity_ref: Some(key.to_owned()),
        remediation: format!("reply to one by its ACT key; eawf question show {key} lists them"),
    }
    .into())
}

/// The usage error of a reply to the question `key` imported from eawf
/// 0.7.4.
fn imported(key: &str) -> Failure {
    UsageError {
        message: format!("{key} was imported from eawf 0.7.4 and can be read, not answered"),
        entity_ref: Some(key.to_owned()),
        remediation: format!("read it with eawf question show {key}"),
    }
    .into()
}

/// Refuses a bulk reply to `named`, the questions `key` names, none of which
/// waits for an answer any more, and names each answer.
fn all_settled(invocation: &Invocation, key: &str, named: &[&Question]) -> Failure {
    let answers: Vec<String> = named
        .iter()
        .map(|question| format!("{} {}", question.key, settled(question)))
        .collect();
    hub_call::refuse(
        invocation,
        vec![hub_call::refusal(
            ErrorCode::IllegalTransition,
            format!(
                "{key} no longer waits for an answer: {}",
                answers.join("; ")
            ),
            Some(key.to_owned()),
            "run eawf question list to see the questions that wait",
        )],
    )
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

/// How `question`, which no longer waits, was settled, as the end of a
/// sentence that starts with its key.
pub(super) fn settled(question: &Question) -> String {
    let Some(sealed) = &question.resolution else {
        return "was withdrawn without an answer".to_owned();
    };
    let by = match &sealed.by {
        ResolvedBy::Operator(operator) => operator.as_str(),
        ResolvedBy::Policy { principal, .. } | ResolvedBy::WindowDefault { principal, .. } => {
            principal
        }
    };
    let sent_back = if question.status == QuestionStatus::Withdrawn {
        "was sent back"
    } else {
        "sealed"
    };
    plain(&format!(
        "{sent_back}: {} by {by}",
        sealed.option_ids.join(", ")
    ))
}

/// Renders the reply `answered`: each answer taken with what followed it,
/// then the questions of its set that still wait and the next command.
/// `after` is the set as it is now.
fn answer_text(
    hub: &mut Hub<'_>,
    main_root: &Path,
    answered: &QuestionAnswer,
    after: &OpenedSet,
    out: &mut dyn Write,
) -> io::Result<()> {
    let replayed = if answered.replayed { " (replayed)" } else { "" };
    let mut next_shown = false;
    let now_answered = after.questions.iter().filter(|question| {
        let sealed = question.resolution.as_ref();
        sealed.is_some_and(|sealed| answered.resolutions.contains(sealed))
    });
    for question in now_answered {
        writeln!(out, "{} {}{replayed}", question.key, settled(question))?;
        let approved = question.outcome() == Some(OptionEffect::Approve);
        if let OnSeal::SetLogin { provider, value } = &question.on_seal {
            // The setting may have changed since the answer a replay repeats.
            if !answered.replayed {
                writeln!(out, "accounts.{provider}.auth is {value} in your user file")?;
            }
        } else if approved && matches!(question.on_seal, OnSeal::ApplyPlan { .. }) {
            // The option says what the approval was to do, which another
            // plan may have undone, so the hub is asked what holds now.
            next_shown |= replaced_text(hub, main_root, question, out)?
                || milestone_text(hub, main_root, question, out)?;
        } else {
            for option in picked(question) {
                text_lines(out, "  ", &option.consequence)?;
            }
        }
    }
    let waiting: Vec<&str> = after
        .questions
        .iter()
        .filter(|question| question.status == QuestionStatus::Waiting)
        .map(|question| question.key.as_str())
        .collect();
    if !waiting.is_empty() {
        wrapped(out, "still waiting: ", "    | ", &waiting.join(", "))?;
        return writeln!(out, "next: eawf question show {}", after.set.key);
    }
    if next_shown {
        return Ok(());
    }
    writeln!(out, "next: eawf question list")
}

/// Renders the reply `answered` to the questions `named`, as they were before
/// it, when the set cannot be read again: only the answers taken.
fn bare_text(
    answered: &QuestionAnswer,
    named: &[&Question],
    out: &mut dyn Write,
) -> io::Result<()> {
    let replayed = if answered.replayed { " (replayed)" } else { "" };
    let revises = |id: &String| {
        let mut options = named.iter().flat_map(|question| &question.options);
        options.any(|option| option.id == *id && option.effect == OptionEffect::Revise)
    };
    for sealed in &answered.resolutions {
        let taken = if sealed.option_ids.iter().any(revises) {
            "was sent back"
        } else {
            "sealed"
        };
        let picked = sealed.option_ids.join(", ");
        writeln!(out, "{} {taken}: {picked}{replayed}", answered.set_key)?;
    }
    Ok(())
}

/// Renders that the plan of the approved plan question `question` was
/// replaced since, with the plan question of its Milestone that waits now;
/// returns whether that holds.
pub(super) fn replaced_text(
    hub: &mut Hub<'_>,
    main_root: &Path,
    question: &Question,
    out: &mut dyn Write,
) -> io::Result<bool> {
    let OnSeal::ApplyPlan { plan } = &question.on_seal else {
        return Ok(false);
    };
    if question.outcome() != Some(OptionEffect::Approve)
        || hub.plan_replaced(main_root, plan) != Some(true)
    {
        return Ok(false);
    }
    writeln!(
        out,
        "{plan} was replaced since and is SUPERSEDED: this answer changes nothing now"
    )?;
    let params = QuestionReadParams {
        cwd: main_root.to_path_buf(),
        key: None,
        status: None,
        render: Render::Text,
        explain: false,
    };
    let waiting = if let Some(Answer::Question(QuestionView::List(questions))) =
        hub.look("question.read", &params)
    {
        questions.sets
    } else {
        Vec::new()
    };
    let open = waiting
        .iter()
        .flat_map(|opened| &opened.questions)
        .filter(|open| {
            open.status == QuestionStatus::Waiting && open.subject_ref == question.subject_ref
        })
        .find_map(|open| {
            if let OnSeal::ApplyPlan { plan } = &open.on_seal {
                Some((plan, &open.key))
            } else {
                None
            }
        });
    if let Some((plan, key)) = open {
        writeln!(out, "the plan that waits for an answer now is {plan}:")?;
        writeln!(out, "    eawf question show {key}")?;
    } else {
        writeln!(out, "no plan of its Milestone waits for an answer")?;
        writeln!(out, "next: eawf question list")?;
    }
    Ok(true)
}

/// Renders the Milestone of the approved plan question `question` as it is
/// now, with the command that lists its Tasks, and returns whether it could
/// be read.
pub(super) fn milestone_text(
    hub: &mut Hub<'_>,
    main_root: &Path,
    question: &Question,
    out: &mut dyn Write,
) -> io::Result<bool> {
    // A URN exposes only its canonical spelling, which ends in the key.
    let subject = question.subject_ref.to_string();
    let key = subject.rsplit('/').next().and_then(|key| key.parse().ok());
    let Some(now) = key.and_then(|key| hub.milestone_now(main_root, &key)) else {
        return Ok(false);
    };
    writeln!(out, "{}", now.text)?;
    if now.active {
        writeln!(out, "next: eawf task list")?;
    }
    Ok(true)
}

/// The options the answer of `question` picked.
fn picked(question: &Question) -> impl Iterator<Item = &QuestionOption> {
    let ids = question
        .resolution
        .iter()
        .flat_map(|sealed| &sealed.option_ids);
    ids.filter_map(|id| question.options.iter().find(|option| option.id == *id))
}

/// Renders the questions of `named` that a bulk reply left open, with the
/// commands that answer each.
fn left_open_text(named: &[&Question], out: &mut dyn Write) -> io::Result<()> {
    for question in named {
        if question.status == QuestionStatus::Waiting {
            writeln!(out, "{} stays open: only a pick answers it", question.key)?;
            answer_commands(question, out)?;
        }
    }
    Ok(())
}

/// Renders a list of questions, those the hub opened first: each with how it
/// was settled, or the commands that read and answer it.
fn list_text(answer: &Answer, out: &mut dyn Write) -> io::Result<()> {
    let Answer::Question(QuestionView::List(questions)) = answer else {
        return writeln!(out, "{}", render_json(answer).map_err(io::Error::other)?);
    };
    if questions.sets.is_empty() && questions.legacy.is_empty() {
        return writeln!(out, "no questions");
    }
    for question in questions.sets.iter().flat_map(|opened| &opened.questions) {
        wrapped(
            out,
            &format!("{}  ", question.key),
            "    | ",
            &question.question,
        )?;
        if question.status == QuestionStatus::Waiting {
            writeln!(out, "  read it first:")?;
            writeln!(out, "    eawf question show {}", question.key)?;
            answer_commands(question, out)?;
        } else {
            writeln!(out, "  {} {}", question.key, settled(question))?;
        }
    }
    for row in &questions.legacy {
        let named = |names: [&str; 2]| {
            names
                .iter()
                .find_map(|name| row.get(*name).and_then(Value::as_str))
        };
        match (named(["id", "key"]), named(["question", "title"])) {
            (Some(key), title) => {
                let head = format!("{}  ", plain(key));
                wrapped(out, &head, "    | ", title.unwrap_or_default())?;
            }
            (None, _) => text_lines(out, "", &row.to_string())?,
        }
    }
    Ok(())
}

/// Renders the question or question set `key` in full, with the body of each
/// explanation when `explain`; an imported question as its stored row.
fn view_text(answer: &Answer, key: &str, explain: bool, out: &mut dyn Write) -> io::Result<()> {
    let raw = |out: &mut dyn Write| {
        let text = render_json(answer).map_err(io::Error::other)?;
        writeln!(out, "{text}")
    };
    let Answer::Question(view) = answer else {
        return raw(out);
    };
    let opened = match view {
        QuestionView::Set(opened) => opened,
        QuestionView::One(question) => {
            let text = render_json(&question.legacy).map_err(io::Error::other)?;
            writeln!(out, "{text}")?;
            return writeln!(out, "done: {}", question.done);
        }
        QuestionView::List(_) => return raw(out),
    };
    let set = &opened.set;
    wrapped(out, &format!("{}  ", set.key), "    | ", &set.title)?;
    wrapped(out, "asked by ", "    | ", &set.asked_by.principal)?;
    if let Some(intro) = &set.intro {
        text_lines(out, "", intro)?;
    }
    let mut bulk = false;
    for question in named(opened, key) {
        writeln!(out)?;
        one_text(question, explain, out)?;
        bulk |= question.status == QuestionStatus::Waiting && question.bulk_eligible;
    }
    if bulk && set.bulk.all_recommended {
        writeln!(
            out,
            "\nTo take every recommended option, in your own terminal:"
        )?;
        writeln!(out, "    eawf question reply {key} --all-recommended")?;
    }
    Ok(())
}

/// Renders `question`: what it asks and why, what it shows, its numbered
/// options with a star on each recommended one, the answers it depends on,
/// and how it was settled or the commands that answer it. Each line that a
/// text of the asker begins has a mark, so that it reads as quoted.
fn one_text(question: &Question, explain: bool, out: &mut dyn Write) -> io::Result<()> {
    let key = &question.key;
    wrapped(out, &format!("{key}  "), "    | ", &question.question)?;
    text_lines(out, "  ", &question.explanation.summary)?;
    if explain {
        if let Some(body) = &question.explanation.body {
            text_lines(out, "  ", body)?;
        }
        for term in &question.explanation.terms {
            text_lines(out, "  ", &format!("{}: {}", term.term, term.expansion))?;
        }
    } else if question.explanation.body.is_some() {
        writeln!(out, "  more: eawf question show {key} --explain")?;
    }
    for block in &question.display {
        writeln!(out)?;
        block_text(block, "  ", out)?;
    }
    writeln!(out)?;
    let rest = format!("{OPTION}| ");
    for (number, option) in (1..).zip(&question.options) {
        let star = if option.recommended { "* " } else { "" };
        let head = format!("  {number}. {star}{}: ", option.id);
        wrapped(out, &head, &rest, &option.label)?;
        text_lines(out, OPTION, &option.consequence)?;
        wrapped(out, &format!("{OPTION}cost: "), &rest, &option.cost)?;
        if let Some(lost) = &option.gives_up {
            wrapped(out, &format!("{OPTION}gives up: "), &rest, lost)?;
        }
        if let Some(reason) = option
            .recommended_reason
            .as_ref()
            .filter(|_| option.recommended)
        {
            wrapped(out, &format!("{OPTION}recommended: "), &rest, reason)?;
        }
        for change in &option.overrides {
            let text = format!("{} from {} to {}", change.setting, change.from, change.to);
            wrapped(out, &format!("{OPTION}changes "), &rest, &text)?;
        }
        for block in &option.display {
            block_text(block, OPTION, out)?;
        }
    }
    writeln!(out)?;
    for needed in &question.depends_on {
        let ids = needed.any_of.join(" or ");
        let text = format!(
            "applies only when {} is answered with {ids}",
            needed.question
        );
        wrapped(out, "  ", "    | ", &text)?;
    }
    if question.status == QuestionStatus::Waiting {
        return answer_commands(question, out);
    }
    writeln!(out, "  {key} {}", settled(question))?;
    match question
        .resolution
        .as_ref()
        .and_then(|sealed| sealed.note.as_ref())
    {
        Some(note) => wrapped(out, "  note: ", "    | ", note),
        None => Ok(()),
    }
}

/// The indent of the lines below an option.
const OPTION: &str = "     ";

/// Renders the display block `block` as plain text, each line after
/// `indent`: its own plain rendering when it has one.
fn block_text(block: &DisplayBlock, indent: &str, out: &mut dyn Write) -> io::Result<()> {
    let (title, ascii) = match block {
        DisplayBlock::Text { title, ascii, .. }
        | DisplayBlock::Table { title, ascii, .. }
        | DisplayBlock::Tree { title, ascii, .. }
        | DisplayBlock::Diff { title, ascii, .. }
        | DisplayBlock::Link { title, ascii, .. } => (title, ascii.as_ref()),
        DisplayBlock::Wireframe { title, ascii, .. }
        | DisplayBlock::Diagram { title, ascii, .. } => (title, Some(ascii)),
    };
    if let Some(title) = title {
        text_lines(out, indent, title)?;
    }
    if let Some(ascii) = ascii {
        return kept_lines(out, indent, ascii);
    }
    match block {
        DisplayBlock::Text { markdown, .. } => text_lines(out, indent, markdown),
        DisplayBlock::Table { columns, rows, .. } => {
            for cells in [columns].into_iter().chain(rows) {
                let (first, rest) = (format!("{indent}| "), format!("{indent}|   "));
                wrapped(out, &first, &rest, &cells.join(" | "))?;
            }
            Ok(())
        }
        DisplayBlock::Tree { nodes, .. } => {
            for node in nodes {
                // A deeper tree than this has no room left at the right.
                let level = usize::try_from(node.depth).unwrap_or(usize::MAX).min(8);
                let column = format!("{indent}{}", "  ".repeat(level + 1));
                let text = node.note.as_ref().map_or_else(
                    || node.label.clone(),
                    |note| format!("{} ({note})", node.label),
                );
                // Only a node starts with the dash, whatever its text says.
                let (first, rest) = (format!("{column}- "), format!("{column}  | "));
                wrapped(out, &first, &rest, &text)?;
            }
            Ok(())
        }
        DisplayBlock::Diff { path, unified, .. } => {
            text_lines(out, indent, path)?;
            kept_lines(out, indent, unified)
        }
        DisplayBlock::Link { href, summary, .. } => {
            text_lines(out, indent, &format!("{summary}: {href}"))
        }
        // Their plain rendering is required, so it is printed above.
        DisplayBlock::Wireframe { .. } | DisplayBlock::Diagram { .. } => Ok(()),
    }
}

/// Renders the commands that answer `question`, one line for each option,
/// each to paste into a shell. The one of an option that needs a note ends
/// where the note goes, so that it answers nothing without one.
fn answer_commands(question: &Question, out: &mut dyn Write) -> io::Result<()> {
    if question.select == Select::Multi {
        let fewest = question.min_select.unwrap_or(0);
        let most = question.max_select.map_or_else(
            || question.options.len().to_string(),
            |most| most.to_string(),
        );
        writeln!(
            out,
            "  answer in your own terminal; repeat --pick to choose {fewest} to {most}:"
        )?;
    } else {
        writeln!(out, "  answer in your own terminal with one of:")?;
    }
    for option in &question.options {
        let command = format!(
            "    eawf question reply {} --pick {}",
            question.key, option.id
        );
        if option.effect == OptionEffect::Revise {
            writeln!(out, "{command} --note")?;
            writeln!(
                out,
                "        and after --note, in quotes, what is to change"
            )?;
        } else {
            writeln!(out, "{command}")?;
        }
    }
    Ok(())
}

/// The width text is wrapped at, in characters.
const WIDTH: usize = 80;

/// Writes `text`, its white space and line breaks as single spaces, in lines
/// of at most [`WIDTH`] characters: `first` before the first one and `rest`
/// before each other. A word that does not fit in a line is cut, with a
/// backslash where it goes on, as a terminal would wrap it with no mark.
pub(super) fn wrapped(out: &mut dyn Write, first: &str, rest: &str, text: &str) -> io::Result<()> {
    filled(out, first, rest, text.split_whitespace().map(plain))
}

/// Writes `words` in lines like [`wrapped`], each word as it stands.
pub(super) fn filled(
    out: &mut dyn Write,
    first: &str,
    rest: &str,
    words: impl Iterator<Item = String>,
) -> io::Result<()> {
    let mut line = String::new();
    cut(out, &mut line, rest, first)?;
    let mut empty = true;
    for word in words {
        if !empty && line.chars().count() + 1 + word.chars().count() > WIDTH {
            writeln!(out, "{line}")?;
            rest.clone_into(&mut line);
            empty = true;
        }
        if !empty {
            line.push(' ');
        }
        cut(out, &mut line, rest, &word)?;
        empty = false;
    }
    writeln!(out, "{}", line.trim_end())
}

/// Appends `text` to `line`. While it does not fit in [`WIDTH`], writes the
/// line as far as it does, with a backslash at its end, and goes on after
/// `rest`.
fn cut(out: &mut dyn Write, line: &mut String, rest: &str, text: &str) -> io::Result<()> {
    let mut left = text;
    loop {
        let room = WIDTH.saturating_sub(line.chars().count());
        if left.chars().count() <= room {
            line.push_str(left);
            return Ok(());
        }
        // A full line takes no more, not even the backslash.
        let (fits, more) = match left.char_indices().nth(room.saturating_sub(1)) {
            Some((at, _)) => left.split_at(at),
            None => (left, ""),
        };
        let mark = if room == 0 { "" } else { "\\" };
        writeln!(out, "{line}{fits}{mark}")?;
        rest.clone_into(line);
        left = more;
    }
}

/// Writes each line of `text` after `indent`, wrapped and marked as quoted,
/// so that no line of it reads as one this verb wrote.
pub(super) fn text_lines(out: &mut dyn Write, indent: &str, text: &str) -> io::Result<()> {
    let quote = format!("{indent}| ");
    text.lines()
        .try_for_each(|line| wrapped(out, &quote, &quote, line))
}

/// Writes each line of `text` after `indent` as it stands but quoted and,
/// when too long, cut like [`text_lines`], for text whose columns carry
/// meaning.
fn kept_lines(out: &mut dyn Write, indent: &str, text: &str) -> io::Result<()> {
    let quote = format!("{indent}| ");
    text.lines().try_for_each(|text| {
        let mut line = quote.clone();
        cut(out, &mut line, &quote, &plain(&text.replace('\t', "    ")))?;
        writeln!(out, "{line}")
    })
}

#[cfg(test)]
mod tests {
    use eawf_model::question::{DisplayBlock, OptionEffect, TreeNode, login_question};
    use eawf_model::question_read::QuestionAnswer;
    use serde_json::json;

    use super::{WIDTH, bare_text, block_text, kept_lines, text_lines, wrapped};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn text(
        render: impl FnOnce(&mut Vec<u8>) -> std::io::Result<()>,
    ) -> Result<String, Box<dyn std::error::Error>> {
        let mut out = Vec::new();
        render(&mut out)?;
        Ok(String::from_utf8(out)?)
    }

    #[test]
    fn wrapped_keeps_the_width_and_marks_where_it_cuts_a_word() -> TestResult {
        assert_eq!(text(|out| wrapped(out, "  ", "    ", ""))?, "\n");
        assert_eq!(
            text(|out| wrapped(out, "a: ", "  ", "one\n\ttwo"))?,
            "a: one two\n"
        );
        let fits = "x".repeat(WIDTH - 2);
        assert_eq!(
            text(|out| wrapped(out, "", "  ", &format!("{fits} y")))?,
            format!("{fits} y\n")
        );
        assert_eq!(
            text(|out| wrapped(out, "", "  ", &format!("{fits} yy")))?,
            format!("{fits}\n  yy\n")
        );
        let long = "x".repeat(WIDTH + 5);
        let first = "x".repeat(WIDTH - 5);
        assert_eq!(
            text(|out| wrapped(out, "", "  | ", &format!("a {long} b")))?,
            format!("a\n  | {first}\\\n  | {} b\n", "x".repeat(10))
        );
        let full = "y".repeat(WIDTH);
        assert_eq!(
            text(|out| wrapped(out, &full, "  | ", "b"))?,
            format!("{full}\n  | b\n")
        );
        let kept = format!("a{}b", " ".repeat(WIDTH - 2));
        assert_eq!(
            text(|out| kept_lines(out, "  ", &kept))?,
            format!("  | a{}\\\n  |     b\n", " ".repeat(WIDTH - 6))
        );
        Ok(())
    }

    #[test]
    fn block_text_shows_a_plan_of_50_tasks_within_the_width() -> TestResult {
        let nodes = (0..50).map(|number| TreeNode {
            depth: 1,
            label: format!("ABC-{number:04} Read the new form of the parser and keep the old one"),
            note: Some(format!(
                "effort M; needs ABC-{:04}; claims src/parser/, tests/parser.rs",
                number + 1
            )),
        });
        let tree = DisplayBlock::Tree {
            id: "plan".to_owned(),
            title: Some("PRV-0001 for MLS-0001".to_owned()),
            ascii: None,
            nodes: nodes.collect(),
        };
        let shown = text(|out| block_text(&tree, "  ", out))?;
        assert!(
            shown.lines().all(|line| line.chars().count() <= WIDTH),
            "{shown}"
        );
        let starts = shown
            .lines()
            .filter(|line| line.starts_with("      - ABC-"));
        assert_eq!(starts.count(), 50, "{shown}");
        Ok(())
    }

    #[test]
    fn bare_text_names_a_revision_as_sent_back() -> TestResult {
        let (_, mut question) = login_question("oauth").map_err(|error| error.message)?;
        question.options[0].id = "revise".to_owned();
        question.options[0].effect = OptionEffect::Revise;
        let other = question.options[1].id.clone();
        for (id, taken) in [("revise", "was sent back"), (&*other, "sealed")] {
            let answered: QuestionAnswer = serde_json::from_value(json!({
                "set_key": "QSET-0001",
                "resolutions": [{
                    "by": "operator",
                    "principal": "OP-0001",
                    "option_ids": [id],
                    "added_options": [],
                    "note": null,
                    "via": "direct",
                    "channel": "cli",
                    "shown": {"explanation": "full", "display": "full"},
                    "decision_digest": format!("sha256:{}", "0".repeat(64)),
                    "attestation": null,
                    "at": "2026-01-01T00:00:00Z",
                }],
                "jobs": [],
                "replayed": false,
            }))?;
            let shown = text(|out| bare_text(&answered, &[&question], out))?;
            assert_eq!(shown, format!("QSET-0001 {taken}: {id}\n"));
        }
        Ok(())
    }

    #[test]
    fn block_text_lets_no_title_forge_or_erase_a_line() -> TestResult {
        let node = |depth, label: &str, note: Option<&str>| TreeNode {
            depth,
            label: label.to_owned(),
            note: note.map(str::to_owned),
        };
        let tree = |nodes| DisplayBlock::Tree {
            id: "plan".to_owned(),
            title: None,
            ascii: None,
            nodes,
        };
        let padded = format!("Do {} - ABC-0009 Forged (effort S)", "x".repeat(68));
        let shown = text(|out| {
            let nodes = vec![
                node(0, "MLS-0001 Ship", Some("new; becomes ACTIVE")),
                node(0, "BAT-0001 A\n      - ABC-0008 Forged", None),
                node(1, "ABC-0001 B\u{1b}[1A\u{1b}[2K\rgone", None),
                node(1, "ABC-0002 C\u{2028}\u{202e}desrever\u{200b}", None),
                node(1, &padded, None),
                node(0, "Batches cancelled with them", None),
                node(3, "a kind of line to come", Some("its note")),
            ];
            block_text(&tree(nodes), "  ", out)
        })?;
        assert_eq!(
            shown,
            format!(
                "    - MLS-0001 Ship (new; becomes ACTIVE)\n\
                 \x20   - BAT-0001 A - ABC-0008 Forged\n\
                 \x20     - ABC-0001 B\u{fffd}[1A\u{fffd}[2K gone\n\
                 \x20     - ABC-0002 C \u{fffd}desrever\u{fffd}\n\
                 \x20     - Do {}\n\
                 \x20       | - ABC-0009 Forged (effort S)\n\
                 \x20   - Batches cancelled with them\n\
                 \x20         - a kind of line to come (its note)\n",
                "x".repeat(68)
            )
        );
        let quoted = text(|out| text_lines(out, "  ", "one\n  ACT-0002 sealed"))?;
        assert_eq!(quoted, "  | one\n  | ACT-0002 sealed\n");
        Ok(())
    }
}
