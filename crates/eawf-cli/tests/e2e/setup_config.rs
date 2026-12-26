//! `eawf setup` item `config`: the user file with `schema_version` and an
//! operator principal, written under `config.lock`, taken from the 0.7.4
//! user file when that names one, never rewritten once it fails
//! `eawf config check`, and nothing written under `~/.eawf/`.

use std::error::Error;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use eawf_cli::setup::SETUP_FILE;
use eawf_config::catalogue::CATALOGUE;
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_layout::process::command;
use eawf_model::setup::{SetupAction, SetupEnvelope, SetupRecord, SetupRow, SetupStatus};
use serde_json::Value;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The principal setup mints when no 0.7.4 user file names one.
const MINTED: &str = "OP-0001";

/// The first line of every user file setup writes.
const SCHEMA_PREFIX: &str = "#:schema https://github.com/";

/// How long a setup blocked on the lock is watched before the lock is let
/// go, and how long it may then take to finish.
const BLOCKED: Duration = Duration::from_millis(300);
const FINISH: Duration = Duration::from_secs(30);

/// A user with a fresh home folder and a fresh hub home.
struct World {
    home: TempDir,
    hub: TempDir,
}

impl World {
    fn new() -> TestResult<Self> {
        Ok(Self {
            home: TempDir::new()?,
            hub: TempDir::new()?,
        })
    }

    /// The user file of the test instance.
    fn user_file(&self) -> PathBuf {
        self.hub.path().join("config").join("config.toml")
    }

    /// The lock beside the user file.
    fn lock_file(&self) -> PathBuf {
        self.hub.path().join("config").join("config.lock")
    }

    /// The 0.7.4 user file of this home.
    fn legacy_file(&self) -> PathBuf {
        self.home
            .path()
            .join(".config")
            .join("eawf")
            .join("config.yaml")
    }

    fn setup(&self, args: &[&str]) -> Command {
        let mut command = command(env!("CARGO_BIN_EXE_eawf"));
        command
            .args(["--json", "setup"])
            .args(args)
            .current_dir(self.home.path())
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("xdg"))
            .env("EAWF_HOME", self.hub.path())
            .env_remove("EAWF_INSTANCE")
            .env_remove("EAWF_ROOT")
            .stdin(Stdio::null());
        command
    }

    /// Runs `eawf --json setup` with `args` and returns its `config` row.
    fn config_row(&self, args: &[&str]) -> TestResult<SetupRow> {
        row(&self.setup(args).output()?)
    }
}

/// The `config` row of a `--json` run.
fn row(output: &Output) -> TestResult<SetupRow> {
    let document: Value =
        serde_json::from_slice(&output.stdout).map_err(|error| format!("{error}: {output:?}"))?;
    let envelope: SetupEnvelope = serde_json::from_value(document["result"].clone())?;
    Ok(envelope
        .rows
        .into_iter()
        .find(|row| row.item == "config")
        .ok_or_else(|| format!("no config row: {document}"))?)
}

/// The operator principal the user file at `path` loads with.
fn principal(path: &Path) -> TestResult<Option<String>> {
    let text = fs::read_to_string(path)?;
    let inputs = LayerInputs {
        user: Some(LayerText {
            file: "config.toml",
            text: &text,
        }),
        ..LayerInputs::default()
    };
    let user = load::layers(&CATALOGUE, &inputs)?
        .user
        .ok_or("the user file did not load")?;
    Ok(user
        .model
        .operator
        .and_then(|operator| operator.principal)
        .map(|key| key.as_str().to_owned()))
}

fn record(world: &World) -> TestResult<SetupRecord> {
    Ok(serde_json::from_slice(&fs::read(
        world.hub.path().join(SETUP_FILE),
    )?)?)
}

#[test]
fn setup_config_answered_on_an_empty_config_home_writes_schema_and_a_minted_principal() -> TestResult
{
    let world = World::new()?;
    let row = world.config_row(&["--answer", "config=create"])?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Ok, SetupAction::Fixed),
        "{row:?}"
    );
    assert!(row.detail.contains(MINTED), "{row:?}");

    let file = world.user_file();
    let text = fs::read_to_string(&file)?;
    let mut lines = text.lines();
    let schema = lines.next().ok_or("an empty user file")?;
    assert!(
        schema.starts_with(SCHEMA_PREFIX) && schema.ends_with("/config.schema.json"),
        "{text}"
    );
    assert_eq!(lines.next(), Some("schema_version = \"2.0\""), "{text}");
    assert_eq!(principal(&file)?.as_deref(), Some(MINTED));

    let written = record(&world)?;
    assert_eq!(written.written.len(), 1, "{written:?}");
    assert_eq!(written.written[0].item, "config");
    assert_eq!(written.written[0].path, file);
    assert!(!world.home.path().join(".eawf").exists());
    Ok(())
}

#[test]
fn setup_config_rerun_writes_nothing_and_reports_ok() -> TestResult {
    let world = World::new()?;
    world.config_row(&["--answer", "config=create"])?;
    let file = world.user_file();
    let before = (fs::read(&file)?, fs::metadata(&file)?.modified()?);
    let recorded = fs::read(world.hub.path().join(SETUP_FILE))?;

    let row = world.config_row(&["--answer", "config=create"])?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Ok, SetupAction::None),
        "{row:?}"
    );
    assert_eq!(row.question, None);
    assert_eq!((fs::read(&file)?, fs::metadata(&file)?.modified()?), before);
    assert_eq!(fs::read(world.hub.path().join(SETUP_FILE))?, recorded);
    Ok(())
}

#[test]
fn setup_config_plan_asks_once_with_the_file_and_principal_as_preview() -> TestResult {
    let world = World::new()?;
    let row = world.config_row(&["--plan"])?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Missing, SetupAction::Planned),
        "{row:?}"
    );
    assert_eq!(
        row.fix.as_deref(),
        Some("eawf setup --answer config=create")
    );
    let question = row.question.ok_or("no question")?;
    assert_eq!(question.id, "config");
    assert_eq!(
        question.text,
        "Create the user configuration file and an operator identity?"
    );
    let options: Vec<(&str, bool)> = question
        .options
        .iter()
        .map(|option| (option.id.as_str(), option.recommended))
        .collect();
    assert_eq!(options, [("create", true), ("skip", false)]);
    let create = &question.options[0].label;
    assert!(
        create.contains(&world.user_file().display().to_string())
            && create.contains(&format!("operator.principal = \"{MINTED}\"")),
        "{create}"
    );
    assert!(!world.user_file().exists());
    assert!(!world.hub.path().join(SETUP_FILE).exists());
    Ok(())
}

#[test]
fn setup_config_declined_writes_nothing() -> TestResult {
    let world = World::new()?;
    let row = world.config_row(&["--answer", "config=skip"])?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Missing, SetupAction::Declined),
        "{row:?}"
    );
    assert!(!world.user_file().exists());
    assert!(!world.hub.path().join(SETUP_FILE).exists());
    Ok(())
}

#[test]
fn setup_config_unparsable_file_stays_byte_identical_with_the_row_degraded() -> TestResult {
    let world = World::new()?;
    fs::create_dir_all(world.hub.path().join("config"))?;
    for text in [
        "[operator\nprincipal = \"OP-0002\"\n",
        "schema_version = \"2.0\"\nunknown_key = 1\n",
        "schema_version = \"1.0\"\n",
    ] {
        fs::write(world.user_file(), text)?;
        let row = world.config_row(&["--answer", "config=create"])?;
        assert_eq!(
            (row.status, row.action),
            (SetupStatus::Degraded, SetupAction::None),
            "{text}: {row:?}"
        );
        assert!(
            row.detail.contains("does not pass eawf config check"),
            "{row:?}"
        );
        assert_eq!(row.fix.as_deref(), Some("eawf config check"), "{row:?}");
        assert_eq!(row.question, None, "{row:?}");
        assert_eq!(fs::read_to_string(world.user_file())?, text);
    }
    assert!(!world.hub.path().join(SETUP_FILE).exists());
    Ok(())
}

#[test]
fn setup_config_adds_the_principal_to_a_valid_file_keeping_its_comments() -> TestResult {
    let world = World::new()?;
    fs::create_dir_all(world.hub.path().join("config"))?;
    let text = "# mine\nschema_version = \"2.0\"\n\n[hub]\nmax_runs = 2 # keep\n";
    fs::write(world.user_file(), text)?;

    let row = world.config_row(&["--plan"])?;
    assert_eq!(row.status, SetupStatus::Missing, "{row:?}");
    let row = world.config_row(&["--answer", "config=create"])?;
    assert_eq!(
        (row.status, row.action),
        (SetupStatus::Ok, SetupAction::Fixed),
        "{row:?}"
    );
    let written = fs::read_to_string(world.user_file())?;
    assert!(written.starts_with(text), "{written}");
    assert_eq!(principal(&world.user_file())?.as_deref(), Some(MINTED));
    Ok(())
}

#[test]
fn setup_config_takes_the_principal_of_the_0_7_4_user_file_and_leaves_it_untouched() -> TestResult {
    let world = World::new()?;
    let legacy = world.legacy_file();
    fs::create_dir_all(legacy.parent().ok_or("no folder")?)?;
    let text = "operator:\n  principal: OP-0042\nui:\n  theme: dark\n";
    fs::write(&legacy, text)?;
    let legacy_home = world.home.path().join(".eawf");
    fs::create_dir(&legacy_home)?;

    let row = world.config_row(&["--answer", "config=create"])?;
    assert_eq!(row.status, SetupStatus::Ok, "{row:?}");
    assert_eq!(principal(&world.user_file())?.as_deref(), Some("OP-0042"));
    assert_eq!(fs::read_to_string(&legacy)?, text);
    assert_eq!(fs::read_dir(&legacy_home)?.count(), 0);

    // A 0.7.4 principal that is no principal key is not carried over.
    let world = World::new()?;
    let legacy = world.legacy_file();
    fs::create_dir_all(legacy.parent().ok_or("no folder")?)?;
    fs::write(&legacy, "operator:\n  principal: alice\n")?;
    world.config_row(&["--answer", "config=create"])?;
    assert_eq!(principal(&world.user_file())?.as_deref(), Some(MINTED));
    Ok(())
}

#[test]
fn setup_config_waits_for_another_holder_of_the_config_lock() -> TestResult {
    let world = World::new()?;
    let lock = world.lock_file();
    fs::create_dir_all(lock.parent().ok_or("no folder")?)?;
    let held = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock)?;
    held.lock()?;

    let mut child = world
        .setup(&["--answer", "config=create"])
        .stdout(Stdio::piped())
        .spawn()?;
    thread::sleep(BLOCKED);
    let waited = child.try_wait()?.is_none();
    let unwritten = !world.user_file().exists();
    drop(held);
    let output = wait(child)?;
    assert!(waited, "setup did not wait for the lock");
    assert!(unwritten, "setup wrote the user file under another's lock");
    assert_eq!(row(&output)?.action, SetupAction::Fixed);
    assert_eq!(principal(&world.user_file())?.as_deref(), Some(MINTED));
    Ok(())
}

/// Waits up to [`FINISH`] for `child` and returns its output; kills it
/// when it does not finish.
fn wait(mut child: Child) -> TestResult<Output> {
    let deadline = Instant::now() + FINISH;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            return Err("setup did not finish once the lock was free".into());
        }
        thread::sleep(Duration::from_millis(10));
    }
    Ok(child.wait_with_output()?)
}
