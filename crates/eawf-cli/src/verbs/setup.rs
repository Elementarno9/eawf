//! `eawf setup`: set up this machine for eawf. It needs no hub, so it
//! never exits 4.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::{self, BufRead as _, IsTerminal as _, Write as _};
use std::path::Path;

use eawf_cli::setup::claude_token::{self, TokenError};
use eawf_cli::setup::{self, Context, Item};
use eawf_layout::User;
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::setup::{SetupAction, SetupEnvelope, SetupQuestion, SetupRow, SetupStatus};
use eawf_platform::secret_input::{self, SecretInputError};

use super::{DEV8, Invocation, VERSION, word_not_built};
use crate::cli::{print_envelope, print_text};
use crate::hub_call;
use crate::usage::{self, Failure, UsageError};

/// The item whose question only the operator answers.
const OPERATOR_ITEM: &str = "accounts";

/// The variables that mark an agent session, each with its runtime.
const AGENT_SESSIONS: [(&str, &str); 2] =
    [("CLAUDECODE", "Claude Code"), ("CODEX_THREAD_ID", "Codex")];

/// What the operator does with [`OPERATOR_ITEM`] left unanswered in an
/// agent session.
const OWN_TERMINAL: &str = "run eawf setup in your own terminal";

/// The flag that saves the Claude token, and the command with it.
const CLAUDE_TOKEN: &str = "--claude-token";
const SAVE_TOKEN: &str = "eawf setup --claude-token";

/// What the terminal shows before it takes the Claude token.
const TOKEN_PROMPT: &str = "Paste the token that claude setup-token printed, as one line, and press Enter. It is not shown: ";

/// Arguments of `eawf setup`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Print every row with its question as JSON; ask nothing and write
    /// nothing.
    #[arg(long)]
    pub plan: bool,
    /// Answer an item's question with one of its option ids.
    #[arg(long, value_name = "item=option")]
    pub answer: Vec<String>,
    /// Save the one-year token that `claude setup-token` prints, typed at a
    /// hidden prompt; check nothing else.
    #[arg(long)]
    pub claude_token: bool,
    /// Take the recommended option of every question.
    #[arg(long)]
    pub yes: bool,
    /// Print the planned changes and write nothing.
    #[arg(long)]
    pub dry_run: bool,
    /// Remove what setup installed.
    #[arg(long)]
    pub uninstall: bool,
}

/// Runs `eawf setup`: checks every item this build holds, applies the
/// answers of `--answer` and, on a terminal without `--no-input` or
/// `--json`, the operator's, then prints the rows: as one JSON document
/// under `--json` or `--plan`, else as text. An agent session is never
/// prompted for `accounts`: the row stays as checked, and its fix sends the
/// operator to their own terminal.
///
/// With `--claude-token` it reads the Claude token from the terminal and
/// saves it instead.
///
/// # Errors
///
/// Returns the usage error of `--yes`, `--dry-run` and `--uninstall`,
/// which this build does not run, naming the release planned to build
/// them; of an `--answer` that is not `<item>=<option>`, names an item
/// this build does not hold or an option the item does not offer, naming
/// the valid ids; and of an instance name that does not parse. Refuses
/// with `operator_identity_refused`, exit 2, an answer to `accounts` from
/// an agent session, which `CLAUDECODE` or `CODEX_THREAD_ID` marks, and
/// `--claude-token` from one; [`save_claude_token`] names its other
/// refusals. Returns [`Failure::Exit`] with status 1 after printing the
/// rows when one is missing, and a defect when the home folder or this
/// binary's path is unknown, or `setup.json` cannot be read, parsed or
/// written.
pub fn handle(args: Args, invocation: &Invocation) -> Result<(), Failure> {
    let refused = [
        (args.yes, "--yes"),
        (args.dry_run, "--dry-run"),
        (args.uninstall, "--uninstall"),
    ];
    if let Some((_, flag)) = refused.iter().find(|(given, _)| *given) {
        return Err(word_not_built(invocation, flag, DEV8).into());
    }
    let items = setup::items();
    let answers = answers(&args.answer, &items)?;
    let session = agent_session(|variable| std::env::var_os(variable).is_some());
    let operators = if args.claude_token {
        Some((
            "save the Claude token",
            format!("run {SAVE_TOKEN} in your own terminal"),
        ))
    } else if answers.contains_key(OPERATOR_ITEM) {
        Some(("answer setup item accounts", OWN_TERMINAL.to_owned()))
    } else {
        None
    };
    if let Some((act, fix)) = operators {
        operator_only(invocation, act, OPERATOR_ITEM, &fix)?;
    }
    if args.claude_token {
        return save_claude_token(&args, invocation);
    }
    let context = context(invocation)?;
    let json = invocation.json || args.plan;
    let interactive = !json && !invocation.no_input && io::stdin().is_terminal();
    let mut ask = |question: &SetupQuestion| {
        (interactive && prompts(question, session.is_some()))
            .then(|| prompt(question))
            .flatten()
    };
    let mut envelope =
        setup::run(&context, &items, &answers, args.plan, &mut ask).map_err(|error| {
            let file = context.roots.hub_home.join(setup::SETUP_FILE);
            Failure::Defect(format!("{}: {error}", file.display()))
        })?;
    if interactive && session.is_some() {
        send_to_own_terminal(&mut envelope.rows);
    }
    if json {
        print_envelope(&invocation.verb, &envelope)?;
    } else {
        print_text(&render(&envelope));
    }
    if envelope
        .rows
        .iter()
        .any(|row| row.status == SetupStatus::Missing)
    {
        return Err(Failure::Exit(ExitCode::UserError));
    }
    Ok(())
}

/// Reads the Claude token from the terminal, saves it and prints the file.
///
/// # Errors
///
/// Returns the usage error of a flag that contradicts the prompt or its
/// one line of output, of an input that is no terminal, interrupted or not
/// one whole line, and of text that is no Claude token; none holds a part
/// of what was typed. Returns a defect when the terminal fails or the file
/// or its record cannot be written.
fn save_claude_token(args: &Args, invocation: &Invocation) -> Result<(), Failure> {
    let contradicting = [
        (args.plan, "--plan"),
        (!args.answer.is_empty(), "--answer"),
        (invocation.json, "--json"),
        (invocation.no_input, "--no-input"),
    ];
    if let Some((_, flag)) = contradicting.iter().find(|(given, _)| *given) {
        return Err(UsageError {
            message: format!("{CLAUDE_TOKEN} takes no {flag}: it asks for the token at a prompt"),
            entity_ref: Some((*flag).to_owned()),
            remediation: format!("run {SAVE_TOKEN} alone"),
        }
        .into());
    }
    let context = context(invocation)?;
    let refused = |cause: String, remediation: String| {
        Failure::Usage(UsageError {
            message: format!("no Claude token saved: {cause}"),
            entity_ref: Some(CLAUDE_TOKEN.to_owned()),
            remediation,
        })
    };
    let typed = secret_input::read_line(TOKEN_PROMPT).map_err(|error| match error {
        SecretInputError::NotTerminal => {
            refused(error.to_string(), format!("run {SAVE_TOKEN} in a terminal"))
        }
        SecretInputError::Interrupted
        | SecretInputError::MoreLines
        | SecretInputError::TooLong
        | SecretInputError::NotUnicode => refused(
            error.to_string(),
            format!("run {SAVE_TOKEN} again and paste the token as one line"),
        ),
        SecretInputError::Io(error) => {
            Failure::Defect(format!("cannot read the terminal: {error}"))
        }
    })?;
    let file = claude_token::save(&context, &typed).map_err(|error| match error {
        TokenError::Empty | TokenError::Spaced => refused(
            error.to_string(),
            format!("run {SAVE_TOKEN} again and paste the token as one line"),
        ),
        TokenError::ApiKey => refused(
            error.to_string(),
            format!("run claude setup-token, then {SAVE_TOKEN}; for workers on an API key run eawf config set --user accounts.claude.auth api_key"),
        ),
        TokenError::Write(error) => Failure::Defect(format!(
            "cannot save the Claude token in {}: {error}",
            context.roots.hub_home.display()
        )),
    })?;
    print_text(&format!(
        "Claude token saved in {}\nNext: eawf setup\n",
        file.display()
    ));
    Ok(())
}

/// Returns the variable that marks an agent session, with its runtime;
/// `None` when `is_set` holds for neither.
fn agent_session(is_set: impl Fn(&str) -> bool) -> Option<(&'static str, &'static str)> {
    AGENT_SESSIONS
        .into_iter()
        .find(|(variable, _)| is_set(variable))
}

/// Lets only the operator go on to `act`, which is about `entity_ref`: `fix`
/// tells an agent session what the operator does in their own terminal.
///
/// # Errors
///
/// Prints the refusal and returns [`Failure::Exit`] with exit 2,
/// `operator_identity_refused`, when `CLAUDECODE` or `CODEX_THREAD_ID` marks
/// an agent session.
pub(super) fn operator_only(
    invocation: &Invocation,
    act: &str,
    entity_ref: &str,
    fix: &str,
) -> Result<(), Failure> {
    let session = agent_session(|variable| std::env::var_os(variable).is_some());
    let Some((variable, runtime)) = session else {
        return Ok(());
    };
    Err(hub_call::refuse(
        invocation,
        vec![hub_call::refusal(
            ErrorCode::OperatorIdentityRefused,
            format!(
                "operator_identity_refused: a {runtime} session ({variable} is set) cannot {act}"
            ),
            Some(entity_ref.to_owned()),
            fix,
        )],
    ))
}

/// Whether the terminal may ask `question`: every one but the operator's
/// own when `in_session`, as an agent could type the answer.
fn prompts(question: &SetupQuestion, in_session: bool) -> bool {
    !(in_session && question.id == OPERATOR_ITEM)
}

/// Makes [`OWN_TERMINAL`] the fix of the operator's row among `rows` when
/// its question is unanswered. A missing row keeps its login command, which
/// comes first.
fn send_to_own_terminal(rows: &mut [SetupRow]) {
    for row in rows
        .iter_mut()
        .filter(|row| row.item == OPERATOR_ITEM && row.action == SetupAction::Planned)
    {
        row.fix = Some(match &row.fix {
            Some(login) if row.status == SetupStatus::Missing => {
                format!("{login}, then {OWN_TERMINAL}")
            }
            _ => OWN_TERMINAL.to_owned(),
        });
    }
}

/// Reads the selected instance, its roots, this binary and `PATH`.
fn context(invocation: &Invocation) -> Result<Context, Failure> {
    let (instance, roots) = hub_call::instance(invocation)?;
    let user = User::host().map_err(|error| Failure::Defect(error.to_string()))?;
    let exe = std::env::current_exe().map_err(|error| Failure::Defect(error.to_string()))?;
    let bin_dir = exe
        .parent()
        .map(Path::to_path_buf)
        .ok_or_else(|| Failure::Defect(format!("{} has no folder", exe.display())))?;
    let version = VERSION
        .parse()
        .map_err(|error: eawf_model::seal::FormError| Failure::Defect(error.to_string()))?;
    Ok(Context {
        instance,
        version,
        user,
        roots,
        exe,
        bin_dir,
        path: std::env::var_os("PATH"),
    })
}

/// Parses each `--answer` into an item id and an option id that item
/// offers; a later answer for an item replaces an earlier one.
///
/// # Errors
///
/// Returns the usage error of an answer without `=`, of an item id
/// `items` does not hold, naming theirs, and of an option the item does
/// not offer, naming its options.
fn answers(raw: &[String], items: &[Item]) -> Result<BTreeMap<String, String>, UsageError> {
    let mut answers = BTreeMap::new();
    for answer in raw {
        let Some((id, option)) = answer.split_once('=') else {
            return Err(UsageError {
                message: format!("--answer {answer} is not <item>=<option>"),
                entity_ref: Some(answer.clone()),
                remediation:
                    "write --answer <item>=<option>; eawf setup --plan lists the questions"
                        .to_owned(),
            });
        };
        let Some(item) = items.iter().find(|item| item.id == id) else {
            return Err(UsageError {
                message: format!("unknown setup item: {id}"),
                entity_ref: Some(id.to_owned()),
                remediation: usage::valid_values(items.iter().map(|item| item.id)),
            });
        };
        let options = item.fix.map_or(&[][..], |fix| fix.options);
        if !options.contains(&option) {
            let remediation = if options.is_empty() {
                format!("{id} asks no question; valid values: none")
            } else {
                usage::valid_values(options.iter().copied())
            };
            return Err(UsageError {
                message: format!("{option:?} is not an option of setup item {id}"),
                entity_ref: Some(option.to_owned()),
                remediation,
            });
        }
        answers.insert(id.to_owned(), option.to_owned());
    }
    Ok(answers)
}

/// Asks `question` on the terminal until the operator types one of its
/// option ids, or an empty line for the recommended one; `None` at the
/// end of the input.
fn prompt(question: &SetupQuestion) -> Option<String> {
    let recommended = question.options.iter().find(|option| option.recommended);
    let choices = question
        .options
        .iter()
        .map(|option| {
            let mark = if option.recommended {
                ", recommended"
            } else {
                ""
            };
            format!("{} ({}{mark})", option.id, option.label)
        })
        .collect::<Vec<_>>()
        .join(", ");
    loop {
        print_text(&format!("   ? {} [{choices}] ", question.text));
        // A closed stdout leaves the question unseen; the answer still
        // reads.
        let _ = io::stdout().flush();
        let mut line = String::new();
        if io::stdin().lock().read_line(&mut line).ok()? == 0 {
            return None;
        }
        let typed = line.trim();
        let chosen = if typed.is_empty() {
            recommended
        } else {
            question.options.iter().find(|option| option.id == typed)
        };
        if let Some(option) = chosen {
            return Some(option.id.clone());
        }
    }
}

/// Renders the rows as the terminal shows them: a header, one line per
/// row with its fix, question and action below it, a summary and the
/// next command.
fn render(envelope: &SetupEnvelope) -> String {
    let mut text = format!(
        "Eä setup · instance {} · eawf {}\n",
        envelope.instance, envelope.version
    );
    for (index, row) in envelope.rows.iter().enumerate() {
        let _ = writeln!(
            text,
            "{:>2} {:<14} {:<9} {}",
            index + 1,
            row.item,
            status_word(row.status),
            row.detail
        );
        if let Some(fix) = &row.fix {
            let _ = writeln!(text, "   fix: {fix}");
        }
        if let Some(question) = &row.question {
            let _ = writeln!(text, "   ? {}", question.text);
        }
        if let Some(action) = action_word(row.action) {
            let _ = writeln!(text, "{:18}{action}", "");
        }
    }
    let count = |status: SetupStatus| {
        envelope
            .rows
            .iter()
            .filter(|row| row.status == status)
            .count()
    };
    let _ = writeln!(
        text,
        "Summary: {} ok, {} degraded, {} missing.\nNext: {}",
        count(SetupStatus::Ok),
        count(SetupStatus::Degraded),
        count(SetupStatus::Missing),
        envelope.next
    );
    text
}

const fn status_word(status: SetupStatus) -> &'static str {
    match status {
        SetupStatus::Ok => "ok",
        SetupStatus::Missing => "missing",
        SetupStatus::Degraded => "degraded",
    }
}

/// The word of an action the terminal shows; `None` for an item that asks
/// nothing.
const fn action_word(action: SetupAction) -> Option<&'static str> {
    match action {
        SetupAction::None => None,
        SetupAction::Planned => Some("planned"),
        SetupAction::Fixed => Some("fixed"),
        SetupAction::Declined => Some("declined"),
        SetupAction::Failed => Some("failed"),
    }
}

#[cfg(test)]
mod tests {
    use eawf_cli::setup::{Check, Context, Fix, Item, Outcome};
    use eawf_model::setup::{SetupAction, SetupQuestion, SetupRow, SetupStatus};

    use super::{agent_session, answers, prompts, send_to_own_terminal};

    fn check(_: &Context) -> Check {
        Check {
            status: SetupStatus::Ok,
            detail: String::new(),
            fix: None,
            question: None,
        }
    }

    fn apply(_: &Context, _: &str) -> Result<Outcome, String> {
        Ok(Outcome::Declined)
    }

    const ITEMS: [Item; 2] = [
        Item {
            id: "git",
            check,
            fix: None,
        },
        Item {
            id: "config",
            check,
            fix: Some(Fix {
                options: &["create", "skip"],
                apply,
            }),
        },
    ];

    fn raw(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    fn question(item: &str) -> SetupQuestion {
        SetupQuestion {
            id: item.to_owned(),
            text: String::new(),
            options: Vec::new(),
        }
    }

    #[test]
    fn agent_session_never_prompts_the_accounts_item() {
        for variable in ["CLAUDECODE", "CODEX_THREAD_ID"] {
            let session = agent_session(|name| name == variable);
            assert_eq!(session.map(|(name, _)| name), Some(variable));
            assert!(!prompts(&question("accounts"), session.is_some()));
            assert!(prompts(&question("node"), session.is_some()));
        }
        let session = agent_session(|_| false);
        assert_eq!(session, None);
        assert!(prompts(&question("accounts"), session.is_some()));
        assert!(prompts(&question("node"), session.is_some()));
    }

    #[test]
    fn agent_session_accounts_row_sends_the_operator_to_their_own_terminal() {
        let row = |item: &str, status, action, fix: &str| SetupRow {
            item: item.to_owned(),
            status,
            detail: "as checked".to_owned(),
            fix: Some(fix.to_owned()),
            question: Some(question(item)),
            action,
        };
        let (degraded, missing) = (SetupStatus::Degraded, SetupStatus::Missing);
        let mut rows = [
            row("accounts", degraded, SetupAction::Planned, "answer it"),
            row("accounts", missing, SetupAction::Planned, "codex login"),
            row("accounts", degraded, SetupAction::None, "codex login"),
            row("node", degraded, SetupAction::Planned, "answer it"),
        ];
        let checked = rows.clone();

        send_to_own_terminal(&mut rows);

        let fixes: Vec<_> = rows.iter().filter_map(|row| row.fix.as_deref()).collect();
        assert_eq!(
            fixes,
            [
                "run eawf setup in your own terminal",
                "codex login, then run eawf setup in your own terminal",
                "codex login",
                "answer it",
            ]
        );
        for (row, checked) in rows.iter().zip(&checked) {
            assert_eq!((row.status, row.action), (checked.status, checked.action));
            assert_eq!(row.detail, checked.detail);
        }
    }

    #[test]
    fn answers_take_an_offered_option_and_the_last_answer_per_item() {
        assert!(answers(&[], &ITEMS).unwrap().is_empty());
        let parsed = answers(&raw(&["config=create", "config=skip"]), &ITEMS).unwrap();
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed["config"], "skip");
    }

    #[test]
    fn answers_refuse_an_option_the_item_does_not_offer_naming_its_options() {
        let error = answers(&raw(&["config=maybe"]), &ITEMS).unwrap_err();
        assert_eq!(error.entity_ref.as_deref(), Some("maybe"));
        assert_eq!(error.remediation, "valid values: create, skip");
        let error = answers(&raw(&["config="]), &ITEMS).unwrap_err();
        assert_eq!(error.entity_ref.as_deref(), Some(""));
        let error = answers(&raw(&["git=create"]), &ITEMS).unwrap_err();
        assert_eq!(
            error.remediation,
            "git asks no question; valid values: none"
        );
    }

    #[test]
    fn answers_refuse_an_unknown_item_and_an_answer_without_equals() {
        let error = answers(&raw(&["node=yes"]), &ITEMS).unwrap_err();
        assert_eq!(error.entity_ref.as_deref(), Some("node"));
        assert_eq!(error.remediation, "valid values: git, config");
        let error = answers(&raw(&["config"]), &ITEMS).unwrap_err();
        assert_eq!(error.entity_ref.as_deref(), Some("config"));
        let error = answers(&raw(&["=create"]), &ITEMS).unwrap_err();
        assert_eq!(error.entity_ref.as_deref(), Some(""));
    }
}
