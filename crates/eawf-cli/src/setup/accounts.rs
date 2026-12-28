//! Item `accounts`: the provider logins, the one-time answer which login
//! the Claude workers the hub starts use, and the age of the token that a
//! plan login needs.
//!
//! The answer is `accounts.claude.auth` in the user file, written only
//! from an answer: the question recommends no option, because which login
//! pays for the workers is the operator's choice alone. The write holds
//! `config.lock`, as the `config` item's does, and edits the one key in
//! place. Codex has no question; the row prints the line that says which
//! login Codex workers use.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use eawf_config::catalogue::CATALOGUE;
use eawf_config::edit::{self, Change};
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_config::model::ClaudeAuth;
use eawf_jail::credential::{ClaudeToken, TokenFault};
use eawf_layout::civil::rfc3339_seconds;
use eawf_layout::process::command;
use eawf_model::question::{DisplayBlock, PLAN_LOGIN_NOTICE, login_question};
use eawf_model::setup::{SetupOption, SetupQuestion, SetupStatus};

use super::node::{PROBE_WAIT, probe};
use super::{Check, Context, Fix, Item, Outcome};

/// The user file in the instance's configuration folder.
const USER_FILE: &str = "config.toml";

/// The lock beside the user file that every writer of it holds.
const LOCK_FILE: &str = "config.lock";

/// The key the answer sets.
const AUTH_KEY: [&str; 3] = ["accounts", "claude", "auth"];

/// The options of the login question, which are the values of
/// `accounts.claude.auth`.
const SUBSCRIPTION: &str = "subscription";
const API_KEY: &str = "api_key";
const NONE: &str = "none";

/// The fix of a row whose question is unanswered.
const ANSWER: &str = "eawf setup --answer accounts= followed by one of subscription, api_key, none";

/// The programs whose status names the provider logins.
const CLAUDE: &str = "claude";
const CODEX: &str = "codex";

/// The commands that sign in to each provider.
const CLAUDE_LOGIN: &str = "claude auth login";
const CODEX_LOGIN: &str = "codex login";

/// The commands that make and save the token of a plan login.
const TOKEN_COMMANDS: &str = "claude setup-token, then eawf setup --claude-token";

/// The age from which the row asks for a new token, 30 days before the
/// year a token lasts is over.
const TOKEN_OLD: Duration = Duration::from_secs(335 * 86_400);

/// What the question names as the method when `claude auth status` names
/// none.
const UNKNOWN_METHOD: &str = "unknown";

/// The line that says which login Codex workers use.
const CODEX_LINE: &str = "Codex workers use the login you made with `codex login`. With a ChatGPT plan, this work counts against your plan's Codex allowance. OpenAI allows local and open-source applications to keep using this login and recommends API keys for unattended automation.";

/// Returns the item.
pub(super) const fn item() -> Option<Item> {
    Some(Item {
        id: "accounts",
        check,
        fix: Some(Fix {
            options: &[SUBSCRIPTION, API_KEY, NONE],
            apply,
        }),
    })
}

/// A provider's login as its own status command reports it.
enum Login {
    /// The program is not on `PATH`.
    Absent,
    /// The program reports no login.
    SignedOut,
    /// The program does not start or does not answer within
    /// [`PROBE_WAIT`].
    NoAnswer,
    /// The program reports a login.
    SignedIn,
}

/// Ok when both providers are signed in and the login question is
/// answered. Under the plan login a saved token counts as Claude's login,
/// whatever an installed Claude Code reports of its own. Missing, with the
/// two commands that save one, when the answer is the plan login and no
/// usable token is saved; missing, with the login command, when no provider
/// is signed in; degraded, with the answer as the fix, while the question is
/// unanswered; degraded, with the token's commands, once the token is
/// [`TOKEN_OLD`]; degraded, with the other provider's login command, when
/// only one provider is signed in. The question is asked while
/// `accounts.claude.auth` is unset, and a plan login's row carries the
/// legal page's terms for it and the driver that keeps to them.
fn check(context: &Context) -> Check {
    let file = context.roots.config.join(USER_FILE);
    let auth = match answered(&file) {
        Ok(auth) => auth,
        Err(detail) => {
            return Check {
                status: SetupStatus::Degraded,
                detail,
                fix: Some("eawf config check".to_owned()),
                question: None,
            };
        }
    };
    let (claude, method) = claude(context);
    let codex = codex(context);
    let token = (auth == Some(ClaudeAuth::Subscription))
        .then(|| token(&context.roots.claude_token, SystemTime::now()));
    // A worker signs in with the saved token, not with Claude Code's login.
    let claude_in = match claude {
        Login::SignedIn => true,
        Login::Absent => false,
        Login::SignedOut | Login::NoAnswer => {
            matches!(token, Some((Token::New | Token::Old, _)))
        }
    };
    let codex_in = matches!(codex, Login::SignedIn);
    let (status, fix) = if let Some((Token::Absent, _)) = token {
        (SetupStatus::Missing, Some(TOKEN_COMMANDS))
    } else if !claude_in && !codex_in {
        let login = if matches!(claude, Login::Absent) && !matches!(codex, Login::Absent) {
            CODEX_LOGIN
        } else {
            CLAUDE_LOGIN
        };
        (SetupStatus::Missing, Some(login))
    } else if auth.is_none() {
        (SetupStatus::Degraded, Some(ANSWER))
    } else if let Some((Token::Old, _)) = token {
        (SetupStatus::Degraded, Some(TOKEN_COMMANDS))
    } else if !claude_in {
        (SetupStatus::Degraded, Some(CLAUDE_LOGIN))
    } else if !codex_in {
        (SetupStatus::Degraded, Some(CODEX_LOGIN))
    } else {
        (SetupStatus::Ok, None)
    };
    let claude_detail = match claude {
        Login::Absent => "no claude on PATH".to_owned(),
        Login::SignedOut => "Claude Code is not signed in".to_owned(),
        Login::NoAnswer => format!(
            "claude auth status did not answer within {} s",
            PROBE_WAIT.as_secs()
        ),
        Login::SignedIn => format!("Claude Code is signed in with {method}"),
    };
    let codex_detail = match codex {
        Login::Absent => "no codex on PATH".to_owned(),
        Login::SignedOut => "Codex is not signed in".to_owned(),
        Login::NoAnswer => format!(
            "codex login status did not answer within {} s",
            PROBE_WAIT.as_secs()
        ),
        Login::SignedIn => "Codex is signed in".to_owned(),
    };
    let mut auth_detail = auth.map_or_else(
        || format!("Claude workers are off until you answer: {ANSWER}"),
        |auth| format!("accounts.claude.auth = {}", value(auth)),
    );
    if let Some((_, found)) = token {
        auth_detail = format!("{auth_detail}, {found}");
    }
    let mut detail = format!("{claude_detail}; {codex_detail}; {auth_detail}. {CODEX_LINE}");
    if auth == Some(ClaudeAuth::Subscription) {
        detail.push_str("\n\n");
        detail.push_str(PLAN_LOGIN_NOTICE);
    }
    Check {
        status,
        detail,
        fix: fix.map(str::to_owned),
        question: auth.is_none().then(|| question(&method)).flatten(),
    }
}

/// The state of the token of a plan login.
enum Token {
    /// No usable token is saved.
    Absent,
    /// The token was saved less than [`TOKEN_OLD`] ago.
    New,
    /// The token was saved [`TOKEN_OLD`] ago or earlier.
    Old,
}

/// Returns the state at `now` of the token in `file` and the words that
/// name it, with the day the file was written, UTC. The file is read as a
/// launch reads it, and none of its text is in the words.
fn token(file: &Path, now: SystemTime) -> (Token, String) {
    match ClaudeToken::read(file) {
        Ok(_) => {}
        Err(TokenFault::Missing) => {
            return (
                Token::Absent,
                format!("no Claude token in {}", file.display()),
            );
        }
        Err(fault) => {
            let found = format!("no usable Claude token in {}: {fault}", file.display());
            return (Token::Absent, found);
        }
    }
    let saved = match fs::metadata(file).and_then(|found| found.modified()) {
        Ok(saved) => saved,
        Err(error) => {
            let found = format!("no Claude token in {}: {error}", file.display());
            return (Token::Absent, found);
        }
    };
    // A clock set back leaves a time in the future, which is no age.
    let age = now.duration_since(saved).unwrap_or_default();
    let seconds = saved
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let stamp = rfc3339_seconds(seconds);
    let day = stamp.split('T').next().unwrap_or_default();
    if age < TOKEN_OLD {
        (Token::New, format!("Claude token saved on {day}"))
    } else {
        let found = format!("Claude token saved on {day}, and a token lasts one year");
        (Token::Old, found)
    }
}

/// The option id and the value written for `auth`.
const fn value(auth: ClaudeAuth) -> &'static str {
    match auth {
        ClaudeAuth::Subscription => SUBSCRIPTION,
        ClaudeAuth::ApiKey => API_KEY,
        ClaudeAuth::None => NONE,
    }
}

/// The login question with the notice and the line naming `method`, the
/// `authMethod` that `claude auth status` printed, as its text; a method
/// too long for the question's display block is named unknown, as one the
/// program did not print is. `None` only if the model's question with the
/// unknown method does not validate.
fn question(method: &str) -> Option<SetupQuestion> {
    let (_, question) = login_question(method)
        .or_else(|_| login_question(UNKNOWN_METHOD))
        .ok()?;
    let mut parts = vec![question.question.as_str()];
    parts.extend(question.explanation.body.as_deref());
    parts.extend(question.display.iter().filter_map(|block| {
        if let DisplayBlock::Text { markdown, .. } = block {
            Some(markdown.as_str())
        } else {
            None
        }
    }));
    Some(SetupQuestion {
        id: "accounts".to_owned(),
        text: parts.join("\n\n"),
        options: question
            .options
            .iter()
            .map(|option| SetupOption {
                id: option.id.clone(),
                label: option.label.clone(),
                recommended: option.recommended,
            })
            .collect(),
    })
}

/// Returns the Claude login and the `authMethod` that `claude auth
/// status` printed: signed in when it exits 0, as a signed-out program
/// exits 1. The method is [`UNKNOWN_METHOD`] when the program is absent,
/// does not answer or prints no such field.
fn claude(context: &Context) -> (Login, String) {
    let Some(program) = context.first_on_path(CLAUDE) else {
        return (Login::Absent, UNKNOWN_METHOD.to_owned());
    };
    let mut status = command(program);
    status.args(["auth", "status"]);
    let Some((exit, stdout)) = probe(status) else {
        return (Login::NoAnswer, UNKNOWN_METHOD.to_owned());
    };
    let method = serde_json::from_slice::<serde_json::Value>(&stdout)
        .ok()
        .and_then(|status| status.get("authMethod")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| UNKNOWN_METHOD.to_owned());
    let login = if exit.success() {
        Login::SignedIn
    } else {
        Login::SignedOut
    };
    (login, method)
}

/// Returns the Codex login: signed in when `codex login status` exits 0.
fn codex(context: &Context) -> Login {
    let Some(program) = context.first_on_path(CODEX) else {
        return Login::Absent;
    };
    let mut status = command(program);
    status.args(["login", "status"]);
    match probe(status) {
        Some((exit, _)) if exit.success() => Login::SignedIn,
        Some(_) => Login::SignedOut,
        None => Login::NoAnswer,
    }
}

/// Returns the `accounts.claude.auth` the user file at `file` sets; `None`
/// when the file or the key is absent.
///
/// # Errors
///
/// Returns, in one sentence, why a file that exists cannot be read or
/// does not load.
fn answered(file: &Path) -> Result<Option<ClaudeAuth>, String> {
    let text = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read {}: {error}", file.display())),
    };
    let label = file.display().to_string();
    let inputs = LayerInputs {
        user: Some(LayerText {
            file: &label,
            text: &text,
        }),
        ..LayerInputs::default()
    };
    let layers = load::layers(&CATALOGUE, &inputs).map_err(|error| {
        format!(
            "{} does not load, so accounts.claude.auth is unknown: {error}",
            file.display()
        )
    })?;
    Ok(layers
        .user
        .and_then(|user| user.model.accounts)
        .and_then(|accounts| accounts.claude)
        .and_then(|claude| claude.auth))
}

/// Sets `accounts.claude.auth` to `option` in the user file, holding
/// `config.lock` from the read to the rename. The file must exist: the
/// `config` item creates it with the operator identity.
fn apply(context: &Context, option: &str) -> Result<Outcome, String> {
    let file = context.roots.config.join(USER_FILE);
    if !file.is_file() {
        return Err(format!(
            "no user configuration file {}; create it first: eawf setup --answer config=create",
            file.display()
        ));
    }
    let lock = context.roots.config.join(LOCK_FILE);
    let _held = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock)
        .and_then(|held| held.lock().map(|()| held))
        .map_err(|error| format!("cannot lock {}: {error}", lock.display()))?;
    let text = fs::read_to_string(&file)
        .map_err(|error| format!("cannot read {}: {error}", file.display()))?;
    let value = edit::literal(&format!("\"{option}\"")).map_err(|error| error.to_string())?;
    let text = edit::apply(&text, &AUTH_KEY, &Change::Set(value)).map_err(|error| {
        format!(
            "cannot set accounts.claude.auth in {}: {error}",
            file.display()
        )
    })?;
    replace(&file, &text).map_err(|error| format!("cannot write {}: {error}", file.display()))?;
    Ok(Outcome::Fixed(vec![file]))
}

/// Replaces `file` with `text`: a sibling file is written and synced,
/// then renamed over `file`, so a reader never sees half of it.
fn replace(file: &Path, text: &str) -> io::Result<()> {
    let mut staged = file.as_os_str().to_owned();
    staged.push(".eawf-new");
    let staged = PathBuf::from(staged);
    let written = File::create(&staged)
        .and_then(|mut out| out.write_all(text.as_bytes()).and_then(|()| out.sync_all()))
        .and_then(|()| fs::rename(&staged, file));
    if written.is_err() {
        // The write's own error is the one reported.
        let _ = fs::remove_file(&staged);
    }
    written
}

#[cfg(test)]
mod tests {
    use super::{UNKNOWN_METHOD, item, question};

    #[test]
    fn question_offers_exactly_the_options_the_fix_accepts_none_recommended() {
        let fix = item().and_then(|item| item.fix).map(|fix| fix.options);
        let question = question(UNKNOWN_METHOD).unwrap();
        let ids: Vec<&str> = question.options.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(Some(ids.as_slice()), fix);
        assert!(question.options.iter().all(|option| !option.recommended));
    }

    #[test]
    fn question_names_a_method_too_long_for_its_block_unknown() {
        let long = "m".repeat(100_000);
        let text = question(&long).unwrap().text;
        assert!(!text.contains(&long));
        assert!(text.ends_with(&format!(": {UNKNOWN_METHOD}")), "{text}");
    }
}
