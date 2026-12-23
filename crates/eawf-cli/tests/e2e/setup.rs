//! `eawf setup` with no hub: the rows binary, legacy and git with every
//! field of the envelope, `--plan` writing nothing, exit 1 with a missing
//! row and 0 without, the usage errors of `--answer` and of the flags this
//! build does not run, and the record `setup.json`.

use std::collections::BTreeSet;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

use eawf_cli::setup::{SETUP_FILE, record};
use eawf_layout::BUILD_INSTANCE;
use eawf_layout::process::command;
use eawf_model::seal::{UtcTimestamp, Version};
use eawf_model::setup::{SetupAction, SetupEnvelope, SetupRecord, SetupRow, SetupStatus};
use serde_json::Value;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// The first items of the checklist, in order; the items after them
/// depend on the host.
const ITEMS: [&str; 3] = ["binary", "legacy", "git"];

/// The fields of the envelope and of each of its rows.
const ENVELOPE_FIELDS: [&str; 4] = ["instance", "next", "rows", "version"];
const ROW_FIELDS: [&str; 6] = ["action", "detail", "fix", "item", "question", "status"];

/// The install hint of the `git` row on this platform.
#[cfg(target_os = "linux")]
const GIT_HINT: &str = "install git with the system package manager, such as sudo apt install git";
#[cfg(target_os = "macos")]
const GIT_HINT: &str = "xcode-select --install";
#[cfg(windows)]
const GIT_HINT: &str = "winget install --id Git.Git --exact";

/// A user with a fresh home folder and a fresh hub home, so no hub runs.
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

    /// Runs `eawf` with `args`, `PATH` set to `path` and no terminal.
    fn eawf(&self, path: &OsString, args: &[&str]) -> TestResult<Output> {
        Ok(command(env!("CARGO_BIN_EXE_eawf"))
            .args(args)
            .current_dir(self.home.path())
            .env("PATH", path)
            .env("HOME", self.home.path())
            .env("USERPROFILE", self.home.path())
            .env("EAWF_HOME", self.hub.path())
            .env_remove("EAWF_INSTANCE")
            .env_remove("EAWF_ROOT")
            .stdin(Stdio::null())
            .output()?)
    }
}

/// The folders of the test's `PATH` that hold no `eawf`, so git runs and
/// no other eawf is found.
fn path_without_eawf() -> TestResult<OsString> {
    let name = format!("eawf{}", std::env::consts::EXE_SUFFIX);
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<PathBuf> = std::env::split_paths(&path)
        .filter(|dir| !dir.join(&name).exists())
        .collect();
    Ok(std::env::join_paths(dirs)?)
}

/// A `PATH` of one empty folder: no git and no eawf.
fn empty_path(world: &World) -> TestResult<OsString> {
    let dir = world.home.path().join("empty-bin");
    fs::create_dir(&dir)?;
    Ok(std::env::join_paths([dir])?)
}

/// The one JSON document on stdout.
fn document(output: &Output) -> TestResult<Value> {
    let documents = serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter::<Value>()
        .collect::<Result<Vec<Value>, _>>()?;
    match documents.as_slice() {
        [document] => Ok(document.clone()),
        _ => Err(format!(
            "{} documents on stdout: {}",
            documents.len(),
            String::from_utf8_lossy(&output.stdout)
        )
        .into()),
    }
}

/// The setup envelope of a `--json` run, checked field by field.
fn setup_envelope(output: &Output) -> TestResult<SetupEnvelope> {
    let document = document(output)?;
    assert_eq!(document["status"], "ok", "{document}");
    assert_eq!(document["operation"], "setup", "{document}");
    let result = &document["result"];
    assert_eq!(keys(result), BTreeSet::from(ENVELOPE_FIELDS), "{result}");
    for row in result["rows"].as_array().ok_or("rows is no list")? {
        assert_eq!(keys(row), BTreeSet::from(ROW_FIELDS), "{row}");
    }
    Ok(serde_json::from_value(result.clone())?)
}

fn keys(value: &Value) -> BTreeSet<&str> {
    value
        .as_object()
        .map(|map| map.keys().map(String::as_str).collect())
        .unwrap_or_default()
}

fn row<'a>(envelope: &'a SetupEnvelope, item: &str) -> TestResult<&'a SetupRow> {
    Ok(envelope
        .rows
        .iter()
        .find(|row| row.item == item)
        .ok_or_else(|| format!("no {item} row"))?)
}

/// The names in `dir`.
fn entries(dir: &Path) -> TestResult<Vec<OsString>> {
    Ok(fs::read_dir(dir)?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<_, _>>()?)
}

/// The exit status of a run whose rows are those of `envelope`: 1 when a
/// row is missing, else 0.
fn exit_code(envelope: &SetupEnvelope) -> i32 {
    i32::from(
        envelope
            .rows
            .iter()
            .any(|row| row.status == SetupStatus::Missing),
    )
}

/// The exit status of a run of `world` with the test's `PATH`, read from
/// its `--plan --json` rows.
fn present_exit_code(world: &World) -> TestResult<i32> {
    let output = world.eawf(&path_without_eawf()?, &["setup", "--plan", "--json"])?;
    Ok(exit_code(&setup_envelope(&output)?))
}

/// The one usage error of a refused `--json` command line.
fn usage_error(output: &Output) -> TestResult<Value> {
    assert_eq!(output.status.code(), Some(1));
    let document = document(output)?;
    assert_eq!(document["status"], "refused", "{document}");
    let error = document["errors"][0].clone();
    assert_eq!(error["code"], "usage_error", "{document}");
    Ok(error)
}

#[test]
fn setup_plan_prints_binary_legacy_and_git_with_every_field_and_writes_nothing() -> TestResult {
    let world = World::new()?;
    let output = world.eawf(&path_without_eawf()?, &["setup", "--plan", "--json"])?;
    assert!(output.stderr.is_empty(), "{output:?}");
    let envelope = setup_envelope(&output)?;
    assert_eq!(
        output.status.code(),
        Some(exit_code(&envelope)),
        "{output:?}"
    );
    let items: Vec<&str> = envelope.rows.iter().map(|row| row.item.as_str()).collect();
    assert_eq!(items.get(..ITEMS.len()), Some(&ITEMS[..]), "{items:?}");
    assert_eq!(envelope.instance, "test");
    assert_eq!(envelope.version.as_str(), VERSION);
    assert!(!envelope.next.is_empty());
    for row in &envelope.rows[..ITEMS.len()] {
        assert_eq!(row.question, None, "{row:?}");
        assert_eq!(row.action, SetupAction::None, "{row:?}");
        assert!(!row.detail.is_empty(), "{row:?}");
    }
    assert_eq!(entries(world.hub.path())?, Vec::<OsString>::new());
    assert_eq!(entries(world.home.path())?, Vec::<OsString>::new());

    // --plan prints JSON without --json.
    let output = world.eawf(&path_without_eawf()?, &["setup", "--plan"])?;
    assert_eq!(
        output.status.code(),
        Some(exit_code(&envelope)),
        "{output:?}"
    );
    assert_eq!(setup_envelope(&output)?.rows.len(), envelope.rows.len());
    Ok(())
}

#[test]
fn setup_binary_row_degraded_for_a_dev_instance_build_and_off_path() -> TestResult {
    let world = World::new()?;
    let output = world.eawf(&path_without_eawf()?, &["setup", "--plan", "--json"])?;
    let envelope = setup_envelope(&output)?;
    let binary = row(&envelope, "binary")?;
    assert_eq!(binary.status, SetupStatus::Degraded, "{binary:?}");
    assert!(binary.detail.contains(VERSION), "{binary:?}");
    assert_eq!(
        binary.detail.contains("a contributor build"),
        BUILD_INSTANCE == "dev",
        "{binary:?}"
    );
    let fix = binary.fix.as_deref().ok_or("no fix")?;
    assert!(
        fix.starts_with("add ") && fix.ends_with(" to PATH"),
        "{fix}"
    );
    Ok(())
}

#[test]
fn setup_legacy_row_ok_names_a_0_7_4_home_and_leaves_it_untouched() -> TestResult {
    let world = World::new()?;
    let output = world.eawf(&path_without_eawf()?, &["setup", "--plan", "--json"])?;
    let legacy = row(&setup_envelope(&output)?, "legacy")?.clone();
    assert_eq!(legacy.status, SetupStatus::Ok);
    assert_eq!(legacy.detail, "no eawf 0.7 found");

    let legacy_home = world.home.path().join(".eawf");
    fs::create_dir(&legacy_home)?;
    let output = world.eawf(&path_without_eawf()?, &["setup", "--json"])?;
    let legacy = row(&setup_envelope(&output)?, "legacy")?.clone();
    assert_eq!(legacy.status, SetupStatus::Ok);
    assert_eq!(
        legacy.detail,
        "0.7.4 found; it is left untouched; import a repository with eawf import"
    );
    assert_eq!(entries(&legacy_home)?, Vec::<OsString>::new());
    Ok(())
}

#[cfg(unix)]
#[test]
fn setup_legacy_row_degraded_when_a_0_7_binary_shadows_this_one() -> TestResult {
    use std::os::unix::fs::PermissionsExt as _;

    let world = World::new()?;
    let bin = world.home.path().join("legacy-bin");
    fs::create_dir(&bin)?;
    let legacy = bin.join("eawf");
    fs::write(&legacy, "#!/bin/sh\necho 0.7.4\n")?;
    fs::set_permissions(&legacy, fs::Permissions::from_mode(0o755))?;
    let mut dirs = vec![bin];
    dirs.extend(std::env::split_paths(&path_without_eawf()?));
    let path = std::env::join_paths(dirs)?;

    let output = world.eawf(&path, &["setup", "--plan", "--json"])?;
    let envelope = setup_envelope(&output)?;
    assert_eq!(
        output.status.code(),
        Some(exit_code(&envelope)),
        "degraded is no missing row"
    );
    let row = row(&envelope, "legacy")?.clone();
    assert_eq!(row.status, SetupStatus::Degraded, "{row:?}");
    assert!(
        row.detail.contains(&legacy.display().to_string()),
        "{row:?}"
    );
    let fix = row.fix.ok_or("no fix")?;
    assert!(fix.contains(" before "), "{fix}");

    // A first eawf of another version shadows nothing.
    fs::write(&legacy, "#!/bin/sh\necho eawf 0.1.0\n")?;
    let output = world.eawf(&path, &["setup", "--plan", "--json"])?;
    assert_eq!(row_status(&output, "legacy")?, SetupStatus::Ok);
    Ok(())
}

#[cfg(unix)]
fn row_status(output: &Output, item: &str) -> TestResult<SetupStatus> {
    Ok(row(&setup_envelope(output)?, item)?.status)
}

#[test]
fn setup_git_row_missing_with_the_platform_install_hint() -> TestResult {
    let world = World::new()?;
    let output = world.eawf(&empty_path(&world)?, &["setup", "--plan", "--json"])?;
    let envelope = setup_envelope(&output)?;
    let git = row(&envelope, "git")?;
    assert_eq!(git.status, SetupStatus::Missing, "{git:?}");
    assert_eq!(git.fix.as_deref(), Some(GIT_HINT));
    assert_eq!(envelope.next, GIT_HINT);
    Ok(())
}

#[test]
fn setup_with_the_hub_down_exits_1_with_a_missing_row_and_0_without() -> TestResult {
    let world = World::new()?;
    let missing = empty_path(&world)?;
    for args in [&["setup"][..], &["setup", "--json"], &["setup", "--plan"]] {
        let output = world.eawf(&missing, args)?;
        assert_eq!(output.status.code(), Some(1), "{args:?} {output:?}");
    }
    let present = path_without_eawf()?;
    let code = present_exit_code(&world)?;
    for args in [&["setup"][..], &["setup", "--json"], &["setup", "--plan"]] {
        let output = world.eawf(&present, args)?;
        assert_eq!(output.status.code(), Some(code), "{args:?} {output:?}");
    }

    let output = world.eawf(&present, &["setup"])?;
    let text = String::from_utf8(output.stdout)?;
    assert!(
        text.starts_with(&format!("Eä setup · instance test · eawf {VERSION}\n")),
        "{text}"
    );
    for item in ITEMS {
        assert!(text.contains(&format!(" {item} ")), "{text}");
    }
    assert!(text.contains("\nSummary: "), "{text}");
    if code == 0 {
        assert!(text.contains(", 0 missing.\nNext: "), "{text}");
    }
    Ok(())
}

#[test]
fn setup_answer_for_an_unknown_item_names_the_valid_item_ids() -> TestResult {
    let world = World::new()?;
    let output = world.eawf(
        &path_without_eawf()?,
        &["--json", "setup", "--answer", "nope=yes"],
    )?;
    let error = usage_error(&output)?;
    assert_eq!(error["entity_ref"], "nope");
    let remediation = error["remediation"].as_str().ok_or("no remediation")?;
    assert!(
        remediation.starts_with("valid values: binary, legacy, git"),
        "{remediation}"
    );
    assert_eq!(entries(world.hub.path())?, Vec::<OsString>::new());
    Ok(())
}

#[test]
fn setup_answer_with_an_option_an_item_does_not_offer_is_a_usage_error() -> TestResult {
    let world = World::new()?;
    let output = world.eawf(
        &path_without_eawf()?,
        &["--json", "setup", "--answer", "git=install"],
    )?;
    let error = usage_error(&output)?;
    assert_eq!(error["entity_ref"], "install");
    assert_eq!(
        error["remediation"],
        "git asks no question; valid values: none"
    );

    let output = world.eawf(
        &path_without_eawf()?,
        &["--json", "setup", "--answer", "git"],
    )?;
    let error = usage_error(&output)?;
    assert_eq!(error["entity_ref"], "git");
    Ok(())
}

#[test]
fn setup_no_input_asks_nothing() -> TestResult {
    let world = World::new()?;
    let code = present_exit_code(&world)?;
    let output = world.eawf(&path_without_eawf()?, &["--no-input", "setup"])?;
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
    let text = String::from_utf8(output.stdout)?;
    // A row prints its question; only a prompt offers options in brackets.
    assert!(
        !text
            .lines()
            .any(|line| line.contains("? ") && line.contains(" [")),
        "{text}"
    );

    let output = world.eawf(&path_without_eawf()?, &["--no-input", "--json", "setup"])?;
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert!(
        setup_envelope(&output)?
            .rows
            .iter()
            .all(|row| !matches!(row.action, SetupAction::Fixed | SetupAction::Declined))
    );
    Ok(())
}

#[test]
fn setup_yes_dry_run_and_uninstall_name_their_planned_release() -> TestResult {
    let world = World::new()?;
    for flag in ["--yes", "--dry-run", "--uninstall"] {
        let output = world.eawf(&path_without_eawf()?, &["--json", "setup", flag])?;
        let error = usage_error(&output)?;
        assert_eq!(error["entity_ref"], flag);
        assert_eq!(
            error["remediation"],
            format!("not built in {VERSION}; planned for 0.1.0-dev.6")
        );
    }
    Ok(())
}

#[test]
fn setup_json_records_one_row_per_written_path_under_the_version() -> TestResult {
    let hub = TempDir::new()?;
    let home = hub.path().join("home");
    let config = hub.path().join("config.toml");
    let schema = hub.path().join("config.schema.json");
    let first: Version = "0.1.0-dev.4".parse()?;
    let second: Version = "0.1.0-dev.5".parse()?;
    let early: UtcTimestamp = "2027-01-14T09:12:40Z".parse()?;
    let late: UtcTimestamp = "2027-01-15T10:00:00Z".parse()?;

    record(
        &home,
        &first,
        "config",
        std::slice::from_ref(&config),
        &early,
    )?;
    let read = || -> TestResult<SetupRecord> {
        Ok(serde_json::from_slice(&fs::read(home.join(SETUP_FILE))?)?)
    };
    let written = read()?;
    assert_eq!(written.version, first);
    assert_eq!(written.written.len(), 1);
    assert_eq!(written.written[0].item, "config");
    assert_eq!(written.written[0].path, config);
    assert_eq!(written.written[0].at, early);

    // A rerun keeps one row per path, in place, with the new time.
    record(
        &home,
        &second,
        "config",
        &[config.clone(), schema.clone()],
        &late,
    )?;
    record(
        &home,
        &second,
        "schema",
        std::slice::from_ref(&schema),
        &late,
    )?;
    let written = read()?;
    assert_eq!(written.version, second);
    let rows: Vec<(&str, &Path, &str)> = written
        .written
        .iter()
        .map(|row| (row.item.as_str(), row.path.as_path(), row.at.as_str()))
        .collect();
    assert_eq!(
        rows,
        [
            ("config", config.as_path(), late.as_str()),
            ("schema", schema.as_path(), late.as_str()),
        ]
    );
    assert_eq!(entries(&home)?, [OsString::from(SETUP_FILE)]);

    record(&home, &second, "config", &[], &late)?;
    assert_eq!(read()?, written, "no file written changes no row");
    Ok(())
}

#[test]
fn setup_json_record_that_does_not_parse_is_refused_and_kept() -> TestResult {
    let hub = TempDir::new()?;
    let file = hub.path().join(SETUP_FILE);
    fs::write(
        &file,
        "{\"version\": \"0.1.0\", \"written\": [], \"extra\": 1}",
    )?;
    let version: Version = VERSION.parse()?;
    let at: UtcTimestamp = "2027-01-14T09:12:40Z".parse()?;
    let error = record(
        hub.path(),
        &version,
        "config",
        std::slice::from_ref(&file),
        &at,
    )
    .err()
    .ok_or("an unknown field was accepted")?;
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
    assert!(fs::read_to_string(&file)?.contains("extra"));
    Ok(())
}

#[test]
fn setup_json_untouched_by_a_run_that_writes_nothing() -> TestResult {
    let world = World::new()?;
    let file = world.hub.path().join(SETUP_FILE);
    let text = "{\n  \"version\": \"0.1.0-dev.4\",\n  \"written\": []\n}\n";
    fs::write(&file, text)?;
    let code = present_exit_code(&world)?;
    let output = world.eawf(&path_without_eawf()?, &["setup"])?;
    assert_eq!(output.status.code(), Some(code), "{output:?}");
    assert_eq!(fs::read_to_string(&file)?, text);
    assert_eq!(entries(world.hub.path())?, [OsString::from(SETUP_FILE)]);
    Ok(())
}
