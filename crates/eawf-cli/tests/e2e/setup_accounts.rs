//! `eawf setup` item `accounts`: the login question asked while
//! `accounts.claude.auth` is unset, with no option recommended; an answer
//! that writes that one key; the plan login's terms; the refusal of an
//! answer from an agent session; the Codex line; and the row's state from
//! fake `claude` and `codex` programs, so no real one runs.
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

use eawf_cli::setup::SETUP_FILE;
use eawf_config::catalogue::CATALOGUE;
use eawf_config::edit::{self, Change};
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_config::model::ClaudeAuth;
use eawf_layout::process::command;
use eawf_model::question::{LOGIN_NOTICE, PLAN_LOGIN_NOTICE};
use eawf_model::setup::{SetupAction, SetupEnvelope, SetupRecord, SetupRow, SetupStatus};
use serde_json::Value;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The start of the line that says which login Codex workers use.
const CODEX_LINE: &str = "Codex workers use the login you made with `codex login`.";

/// The fix of a plan login whose token is missing or nearly a year old.
const TOKEN_FIX: &str = "claude setup-token, then eawf setup --claude-token";

/// The variables that mark an agent session.
const AGENT_SESSIONS: [&str; 2] = ["CLAUDECODE", "CODEX_THREAD_ID"];

/// A user with a fresh home, a fresh hub home and a `PATH` of one folder
/// that holds only the fake programs a test puts there.
struct World {
    home: TempDir,
    hub: TempDir,
}

impl World {
    fn new() -> TestResult<Self> {
        let world = Self {
            home: TempDir::new()?,
            hub: TempDir::new()?,
        };
        fs::create_dir_all(world.bin())?;
        Ok(world)
    }

    fn bin(&self) -> PathBuf {
        self.home.path().join("bin")
    }

    fn user_file(&self) -> PathBuf {
        self.hub.path().join("config").join("config.toml")
    }

    fn stub(&self, name: &str, script: &str) -> TestResult {
        let file = self.bin().join(name);
        fs::write(&file, script)?;
        fs::set_permissions(&file, fs::Permissions::from_mode(0o755))?;
        Ok(())
    }

    /// A `claude` whose `auth status` prints `method` and exits 0 when
    /// `signed_in`, else 1, as Claude Code does.
    fn claude(&self, method: &str, signed_in: bool) -> TestResult {
        let code = i32::from(!signed_in);
        self.stub(
            "claude",
            &format!(
                "#!/bin/sh\n[ \"$1 $2\" = \"auth status\" ] || exit 2\necho '{{\"authMethod\":\"{method}\",\"apiKeySource\":\"none\"}}'\nexit {code}\n"
            ),
        )
    }

    /// A `codex` whose `login status` exits 0 when `signed_in`, else 1.
    fn codex(&self, signed_in: bool) -> TestResult {
        let code = i32::from(!signed_in);
        self.stub(
            "codex",
            &format!("#!/bin/sh\n[ \"$1 $2\" = \"login status\" ] || exit 2\nexit {code}\n"),
        )
    }

    /// `eawf` with `args`, outside any agent session.
    fn eawf(&self, args: &[&str]) -> Command {
        let mut eawf = command(env!("CARGO_BIN_EXE_eawf"));
        eawf.args(args)
            .current_dir(self.home.path())
            .env("PATH", self.bin())
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("xdg"))
            .env("EAWF_HOME", self.hub.path())
            .env_remove("EAWF_INSTANCE")
            .env_remove("EAWF_ROOT")
            .stdin(Stdio::null());
        for variable in AGENT_SESSIONS {
            eawf.env_remove(variable);
        }
        eawf
    }

    /// The `accounts` row of `eawf --json setup` with `args`.
    fn row(&self, args: &[&str]) -> TestResult<SetupRow> {
        let output = self.eawf(&[&["--json", "setup"], args].concat()).output()?;
        accounts_row(&output)
    }

    /// The text `eawf setup` with `args` prints.
    fn text(&self, args: &[&str]) -> TestResult<String> {
        let output = self.eawf(&[&["setup"], args].concat()).output()?;
        Ok(String::from_utf8(output.stdout)?)
    }

    /// Creates the user file through the `config` item and returns it.
    fn user_text(&self) -> TestResult<String> {
        let output = self
            .eawf(&["--json", "setup", "--answer", "config=create"])
            .output()?;
        Ok(fs::read_to_string(self.user_file()).map_err(|error| format!("{error}: {output:?}"))?)
    }

    /// Puts a token file into the hub home, saved `days` days ago.
    fn token(&self, days: u64) -> TestResult {
        let saved = SystemTime::now() - Duration::from_secs(days * 86_400);
        self.token_file(&made_up_token(), saved)
    }

    /// Puts a token file that holds `text` into the hub home, saved at
    /// `saved`.
    fn token_file(&self, text: &str, saved: SystemTime) -> TestResult {
        let file = self.hub.path().join("claude-token");
        fs::write(&file, text)?;
        fs::File::options()
            .write(true)
            .open(file)?
            .set_modified(saved)?;
        Ok(())
    }

    /// The items `setup.json` records a written file for.
    fn recorded(&self) -> TestResult<Vec<(String, PathBuf)>> {
        let record: SetupRecord =
            serde_json::from_slice(&fs::read(self.hub.path().join(SETUP_FILE))?)?;
        Ok(record
            .written
            .into_iter()
            .map(|row| (row.item, row.path))
            .collect())
    }
}

/// A made-up token, joined at run time.
fn made_up_token() -> String {
    ["sk-", "ant-", "oat", "01-", "made-up"].concat()
}

fn accounts_row(output: &Output) -> TestResult<SetupRow> {
    let document: Value =
        serde_json::from_slice(&output.stdout).map_err(|error| format!("{error}: {output:?}"))?;
    let envelope: SetupEnvelope = serde_json::from_value(document["result"].clone())?;
    Ok(envelope
        .rows
        .into_iter()
        .find(|row| row.item == "accounts")
        .ok_or_else(|| format!("no accounts row: {document}"))?)
}

/// The `accounts.claude.auth` the user file at `text` loads with.
fn auth(text: &str) -> TestResult<Option<ClaudeAuth>> {
    let inputs = LayerInputs {
        user: Some(LayerText {
            file: "config.toml",
            text,
        }),
        ..LayerInputs::default()
    };
    let user = load::layers(&CATALOGUE, &inputs)?
        .user
        .ok_or("the user file did not load")?;
    Ok(user
        .model
        .accounts
        .and_then(|accounts| accounts.claude)
        .and_then(|claude| claude.auth))
}

#[test]
fn setup_accounts_unanswered_is_degraded_asks_with_none_recommended_and_writes_nothing()
-> TestResult {
    let world = World::new()?;
    world.claude("claude.ai", true)?;
    world.codex(true)?;
    let before = world.user_text()?;
    let recorded = world.recorded()?;

    for args in [&[][..], &["--plan"][..]] {
        let row = world.row(args)?;
        assert_eq!(
            (row.status, row.action),
            (SetupStatus::Degraded, SetupAction::Planned),
            "{row:?}"
        );
        assert_eq!(
            row.fix.as_deref(),
            Some("eawf setup --answer accounts= followed by one of subscription, api_key, none")
        );
        assert!(
            row.detail
                .contains("Claude workers are off until you answer: eawf setup --answer accounts="),
            "{row:?}"
        );
        let question = row.question.ok_or("no question")?;
        let ids: Vec<&str> = question.options.iter().map(|o| o.id.as_str()).collect();
        assert_eq!(ids, ["subscription", "api_key", "none"]);
        assert!(question.options.iter().all(|option| !option.recommended));
        assert!(question.text.contains(LOGIN_NOTICE), "{}", question.text);
        assert!(
            question
                .text
                .contains("Claude Code on this machine is signed in with: claude.ai"),
            "{}",
            question.text
        );
    }
    assert_eq!(fs::read_to_string(world.user_file())?, before);
    assert_eq!(world.recorded()?, recorded);
    assert_eq!(auth(&before)?, None);
    Ok(())
}

#[test]
fn setup_accounts_answer_api_key_writes_only_accounts_claude_auth() -> TestResult {
    let world = World::new()?;
    world.claude("claude.ai", true)?;
    world.codex(true)?;
    let before = world.user_text()?;

    let row = world.row(&["--answer", "accounts=api_key"])?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Ok, SetupAction::Fixed),
        "{row:?}"
    );
    assert!(
        row.detail.contains("accounts.claude.auth = api_key"),
        "{row:?}"
    );
    assert!(!row.detail.contains(PLAN_LOGIN_NOTICE), "{row:?}");
    let after = fs::read_to_string(world.user_file())?;
    let expected = edit::apply(
        &before,
        &["accounts", "claude", "auth"],
        &Change::Set(edit::literal("\"api_key\"")?),
    )?;
    assert_eq!(after, expected);
    assert_eq!(auth(&after)?, Some(ClaudeAuth::ApiKey));
    assert!(
        world
            .recorded()?
            .contains(&("accounts".to_owned(), world.user_file()))
    );

    let row = world.row(&[])?;
    assert_eq!(
        (row.status, row.action, row.question),
        (SetupStatus::Ok, SetupAction::None, None)
    );
    Ok(())
}

#[test]
fn setup_accounts_subscription_prints_the_plan_login_terms_and_plan_b() -> TestResult {
    let world = World::new()?;
    world.claude("claude.ai", true)?;
    world.codex(true)?;
    world.user_text()?;

    let text = world.text(&["--answer", "accounts=subscription"])?;
    assert!(text.contains(PLAN_LOGIN_NOTICE), "{text}");
    assert!(
        text.contains("Plan B is providers.claude.driver = cli"),
        "{text}"
    );
    assert_eq!(
        auth(&fs::read_to_string(world.user_file())?)?,
        Some(ClaudeAuth::Subscription)
    );
    Ok(())
}

#[test]
fn setup_accounts_answer_from_an_agent_session_exits_2_with_operator_identity_refused() -> TestResult
{
    let world = World::new()?;
    world.claude("claude.ai", true)?;
    let before = world.user_text()?;
    let recorded = world.recorded()?;

    for variable in AGENT_SESSIONS {
        let output = world
            .eawf(&["--json", "setup", "--answer", "accounts=subscription"])
            .env(variable, "1")
            .output()?;
        assert_eq!(output.status.code(), Some(2), "{variable}: {output:?}");
        let document: Value = serde_json::from_slice(&output.stdout)?;
        assert_eq!(document["status"], "refused", "{document}");
        assert_eq!(
            document["errors"][0]["code"], "operator_identity_refused",
            "{document}"
        );
        assert_eq!(
            document["errors"][0]["entity_ref"], "accounts",
            "{document}"
        );
    }
    assert_eq!(fs::read_to_string(world.user_file())?, before);
    assert_eq!(world.recorded()?, recorded);

    // The check itself runs from an agent session; only the answer is
    // the operator's.
    let output = world
        .eawf(&["--json", "setup"])
        .env("CLAUDECODE", "1")
        .output()?;
    assert_ne!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(accounts_row(&output)?.action, SetupAction::Planned);
    Ok(())
}

#[test]
fn setup_accounts_prints_the_codex_line_once() -> TestResult {
    let world = World::new()?;
    world.claude("claude.ai", true)?;
    world.codex(true)?;
    world.user_text()?;

    for args in [&[][..], &["--answer", "accounts=none"][..]] {
        let text = world.text(args)?;
        assert_eq!(text.matches(CODEX_LINE).count(), 1, "{text}");
    }
    Ok(())
}

#[test]
fn setup_accounts_missing_without_a_login_and_degraded_with_one() -> TestResult {
    // No provider program at all.
    let world = World::new()?;
    let row = world.row(&[])?;
    assert_eq!(row.status, SetupStatus::Missing, "{row:?}");
    assert_eq!(row.fix.as_deref(), Some("claude auth login"));
    assert!(row.question.is_some(), "{row:?}");

    // Claude Code signed out, no Codex.
    world.claude("none", false)?;
    let row = world.row(&[])?;
    assert_eq!(row.status, SetupStatus::Missing, "{row:?}");
    assert!(
        row.detail.contains("Claude Code is not signed in"),
        "{row:?}"
    );
    assert_eq!(row.fix.as_deref(), Some("claude auth login"));

    // Only Codex installed, signed out.
    let world = World::new()?;
    world.codex(false)?;
    let row = world.row(&[])?;
    assert_eq!(row.status, SetupStatus::Missing, "{row:?}");
    assert_eq!(row.fix.as_deref(), Some("codex login"));

    // Answered, with Claude Code alone signed in.
    let world = World::new()?;
    world.claude("claude.ai", true)?;
    world.user_text()?;
    let row = world.row(&["--answer", "accounts=none"])?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Degraded, SetupAction::Fixed),
        "{row:?}"
    );
    assert!(
        row.detail
            .contains("Claude Code is signed in with claude.ai"),
        "{row:?}"
    );
    assert!(row.detail.contains("no codex on PATH"), "{row:?}");
    assert_eq!(row.fix.as_deref(), Some("codex login"));

    // Answered, with Codex alone signed in.
    fs::remove_file(world.bin().join("claude"))?;
    world.codex(true)?;
    let row = world.row(&[])?;
    assert_eq!(row.status, SetupStatus::Degraded, "{row:?}");
    assert_eq!(row.fix.as_deref(), Some("claude auth login"));

    // Both signed in.
    world.claude("claude.ai", true)?;
    assert_eq!(world.row(&[])?.status, SetupStatus::Ok);
    Ok(())
}

#[test]
fn setup_accounts_answer_without_a_user_file_fails_and_writes_nothing() -> TestResult {
    let world = World::new()?;
    world.claude("claude.ai", true)?;
    let row = world.row(&["--answer", "accounts=api_key"])?;
    assert_eq!(row.action, SetupAction::Failed, "{row:?}");
    assert!(
        row.detail.contains("eawf setup --answer config=create"),
        "{row:?}"
    );
    assert!(!world.user_file().exists());
    Ok(())
}

#[test]
fn setup_accounts_status_commands_that_hang_count_as_no_login_within_the_time_limit() -> TestResult
{
    let world = World::new()?;
    for program in ["claude", "codex"] {
        world.stub(program, "#!/bin/sh\nPATH=/usr/bin:/bin\nexec sleep 40\n")?;
    }
    let started = Instant::now();
    let row = world.row(&[])?;
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "took {:?}",
        started.elapsed()
    );
    assert_eq!(row.status, SetupStatus::Missing, "{row:?}");
    for found in [
        "claude auth status did not answer within 5 s",
        "codex login status did not answer within 5 s",
    ] {
        assert!(row.detail.contains(found), "{found}: {row:?}");
    }
    let question = row.question.ok_or("no question")?;
    assert!(
        question
            .text
            .contains("Claude Code on this machine is signed in with: unknown"),
        "{}",
        question.text
    );
    Ok(())
}

#[test]
fn setup_accounts_of_a_plan_login_is_missing_without_the_token_file() -> TestResult {
    let world = World::new()?;
    world.claude("claude.ai", true)?;
    world.codex(true)?;
    world.user_text()?;

    let row = world.row(&["--answer", "accounts=subscription"])?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Missing, SetupAction::Fixed),
        "{row:?}"
    );
    assert_eq!(row.fix.as_deref(), Some(TOKEN_FIX));

    // The token's own command signs in, so it comes before a login command.
    world.claude("none", false)?;
    world.codex(false)?;
    let row = world.row(&[])?;
    assert_eq!(row.status, SetupStatus::Missing, "{row:?}");
    assert_eq!(row.fix.as_deref(), Some(TOKEN_FIX));
    Ok(())
}

#[test]
fn setup_accounts_names_the_day_of_the_token_and_warns_from_335_days_on() -> TestResult {
    let world = World::new()?;
    world.claude("claude.ai", true)?;
    world.codex(true)?;
    world.user_text()?;
    world.row(&["--answer", "accounts=subscription"])?;

    // 1970-01-01 is no day a token was saved, but one whose name is known.
    world.token_file(&made_up_token(), SystemTime::UNIX_EPOCH)?;
    let row = world.row(&[])?;
    assert_eq!(row.status, SetupStatus::Degraded, "{row:?}");
    assert!(row.detail.contains("saved on 1970-01-01"), "{row:?}");

    for (days, status, fix) in [
        (0, SetupStatus::Ok, None),
        (334, SetupStatus::Ok, None),
        (335, SetupStatus::Degraded, Some(TOKEN_FIX)),
        (400, SetupStatus::Degraded, Some(TOKEN_FIX)),
    ] {
        world.token(days)?;
        let row = world.row(&[])?;
        assert_eq!(
            (row.status, row.fix.as_deref()),
            (status, fix),
            "{days} days: {row:?}"
        );
        assert!(row.detail.contains("Claude token saved on "), "{row:?}");
    }
    Ok(())
}

#[test]
fn setup_accounts_says_when_the_saved_file_holds_no_usable_token() -> TestResult {
    let world = World::new()?;
    world.claude("claude.ai", true)?;
    world.codex(true)?;
    world.user_text()?;
    world.row(&["--answer", "accounts=subscription"])?;

    let spaced = format!("{}\n{}", made_up_token(), "second-line");
    for text in ["", "\n", spaced.as_str()] {
        world.token_file(text, SystemTime::now())?;
        let row = world.row(&[])?;
        assert_eq!(
            (row.status, row.fix.as_deref()),
            (SetupStatus::Missing, Some(TOKEN_FIX)),
            "{row:?}"
        );
        assert!(row.detail.contains("no usable Claude token"), "{row:?}");
        assert!(!row.detail.contains("saved on"), "{row:?}");
        for part in [made_up_token().as_str(), "second-line"] {
            assert!(!format!("{row:?}").contains(part), "the file is not shown");
        }
    }
    Ok(())
}

#[test]
fn setup_accounts_with_a_token_needs_no_login_of_claude_code() -> TestResult {
    let world = World::new()?;
    world.claude("none", false)?;
    world.codex(true)?;
    world.user_text()?;
    world.row(&["--answer", "accounts=subscription"])?;

    for (codex, days, status, fix) in [
        (true, 0, SetupStatus::Ok, None),
        (false, 0, SetupStatus::Degraded, Some("codex login")),
        (true, 400, SetupStatus::Degraded, Some(TOKEN_FIX)),
        (false, 400, SetupStatus::Degraded, Some(TOKEN_FIX)),
    ] {
        world.codex(codex)?;
        world.token(days)?;
        let row = world.row(&[])?;
        assert_eq!(
            (row.status, row.fix.as_deref()),
            (status, fix),
            "codex {codex}, {days} days: {row:?}"
        );
        assert!(
            row.detail.contains("Claude Code is not signed in"),
            "{row:?}"
        );
    }

    // A Claude Code that does not answer.
    world.stub("claude", "#!/bin/sh\nPATH=/usr/bin:/bin\nexec sleep 40\n")?;
    world.codex(true)?;
    world.token(0)?;
    let row = world.row(&[])?;
    assert_eq!((row.status, row.fix), (SetupStatus::Ok, None));

    // The token does not stand in for the program.
    fs::remove_file(world.bin().join("claude"))?;
    let row = world.row(&[])?;
    assert_eq!(row.status, SetupStatus::Degraded, "{row:?}");
    assert_eq!(row.fix.as_deref(), Some("claude auth login"));
    world.codex(false)?;
    assert_eq!(world.row(&[])?.status, SetupStatus::Missing);
    Ok(())
}

#[test]
fn setup_accounts_on_an_api_key_or_without_claude_asks_for_no_token() -> TestResult {
    let world = World::new()?;
    world.claude("claude.ai", true)?;
    world.codex(true)?;
    world.user_text()?;
    for answer in ["api_key", "none"] {
        let user = fs::read_to_string(world.user_file())?;
        let value = edit::literal(&format!("\"{answer}\""))?;
        let user = edit::apply(&user, &["accounts", "claude", "auth"], &Change::Set(value))?;
        fs::write(world.user_file(), user)?;
        let row = world.row(&[])?;
        assert_eq!((row.status, row.fix), (SetupStatus::Ok, None), "{answer}");
        assert!(!row.detail.contains("token"), "{answer}: {}", row.detail);
    }
    Ok(())
}
