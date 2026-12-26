//! Item `config`: the user configuration file of the instance and the
//! operator identity in it.
//!
//! The file is written here, not through the hub: setup needs no hub, and
//! it is the command that installs one. The write holds `config.lock`
//! beside the file, the lock the hub holds for its own writes, and edits
//! the file key by key, so its comments stay. The 0.7.4 user file is only
//! read.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use eawf_config::catalogue::CATALOGUE;
use eawf_config::edit::{self, Change};
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_config::verbs;
use eawf_model::keys::OperatorKey;
use eawf_model::setup::{SetupOption, SetupQuestion, SetupStatus};
use eawf_model::yaml;
use serde_json::{Map, Value};

use super::{Check, Context, Fix, Item, Outcome};

/// The user file in the instance's configuration folder.
const USER_FILE: &str = "config.toml";

/// The lock beside the user file that every writer of it holds.
const LOCK_FILE: &str = "config.lock";

/// The first line of a user file setup creates: the release asset that
/// holds this build's configuration schema.
const SCHEMA_LINE: &str = concat!(
    "#:schema https://github.com/Elementarno9/eawf/releases/download/v",
    env!("CARGO_PKG_VERSION"),
    "/config.schema.json"
);

/// The `schema_version` line of a user file.
const SCHEMA_VERSION: &str = "schema_version = \"2.0\"";

/// The principal minted when the 0.7.4 user file names none: the first,
/// as only one operator claims a user file.
const FIRST_PRINCIPAL: &str = "OP-0001";

/// The key that holds the principal.
const PRINCIPAL_KEY: [&str; 2] = ["operator", "principal"];

/// The option that writes the file or the principal, and the one that
/// leaves it.
const CREATE: &str = "create";
const SKIP: &str = "skip";

/// Returns the item.
pub(super) const fn item() -> Option<Item> {
    Some(Item {
        id: "config",
        check,
        fix: Some(Fix {
            options: &[CREATE, SKIP],
            apply,
        }),
    })
}

/// What the user file holds.
enum Found {
    /// No user file exists.
    Absent,
    /// The file passes `eawf config check`; its principal, if set.
    Valid {
        text: String,
        principal: Option<OperatorKey>,
    },
    /// The file does not pass `eawf config check`; the check's output.
    Invalid(String),
}

/// Ok with the principal when the file passes `eawf config check` and
/// sets `operator.principal`; missing, asking to write them, when there
/// is no file or no principal; degraded with the check's output when the
/// file fails the check or cannot be read.
fn check(context: &Context) -> Check {
    let file = user_file(context);
    let found = match read(&file) {
        Ok(found) => found,
        Err(error) => return degraded(format!("cannot read {}: {error}", file.display())),
    };
    let detail = match found {
        Found::Valid {
            principal: Some(principal),
            ..
        } => {
            return Check {
                status: SetupStatus::Ok,
                detail: format!("{}, operator {principal}", file.display()),
                fix: None,
                question: None,
            };
        }
        Found::Invalid(report) => {
            return degraded(format!(
                "{} does not pass eawf config check; it is left as it is: {report}",
                file.display()
            ));
        }
        Found::Absent => "no user configuration file".to_owned(),
        Found::Valid {
            principal: None, ..
        } => format!("{} sets no operator.principal", file.display()),
    };
    let principal = principal(context);
    let option = |id: &str, label: String, recommended| SetupOption {
        id: id.to_owned(),
        label,
        recommended,
    };
    Check {
        status: SetupStatus::Missing,
        detail,
        fix: Some(format!("eawf setup --answer config={CREATE}")),
        question: Some(SetupQuestion {
            id: "config".to_owned(),
            text: "Create the user configuration file and an operator identity?".to_owned(),
            options: vec![
                option(
                    CREATE,
                    format!(
                        "write operator.principal = \"{principal}\" to {}",
                        file.display()
                    ),
                    true,
                ),
                option(SKIP, "write nothing".to_owned(), false),
            ],
        }),
    }
}

fn degraded(detail: String) -> Check {
    Check {
        status: SetupStatus::Degraded,
        detail,
        fix: Some("eawf config check".to_owned()),
        question: None,
    }
}

/// Writes the user file with the schema line, `schema_version` and the
/// principal, or adds the principal to a valid file without one, holding
/// `config.lock` from the read to the rename.
fn apply(context: &Context, option: &str) -> Result<Outcome, String> {
    if option == SKIP {
        return Ok(Outcome::Declined);
    }
    let file = user_file(context);
    let folder = &context.roots.config;
    fs::create_dir_all(folder)
        .map_err(|error| format!("cannot create {}: {error}", folder.display()))?;
    #[cfg(windows)]
    eawf_platform::windows::acl::make_private(folder)
        .map_err(|error| format!("cannot make {} private: {error}", folder.display()))?;
    let lock = folder.join(LOCK_FILE);
    let _held = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock)
        .and_then(|held| held.lock().map(|()| held))
        .map_err(|error| format!("cannot lock {}: {error}", lock.display()))?;
    let text =
        match read(&file).map_err(|error| format!("cannot read {}: {error}", file.display()))? {
            Found::Absent => format!("{SCHEMA_LINE}\n{SCHEMA_VERSION}\n"),
            Found::Valid {
                principal: Some(_), ..
            } => return Ok(Outcome::Fixed(Vec::new())),
            Found::Valid { text, .. } => text,
            Found::Invalid(report) => {
                return Err(format!(
                    "{} does not pass eawf config check; it is left as it is: {report}",
                    file.display()
                ));
            }
        };
    let value =
        edit::literal(&format!("\"{}\"", principal(context))).map_err(|error| error.to_string())?;
    let text = edit::apply(&text, &PRINCIPAL_KEY, &Change::Set(value))
        .map_err(|error| format!("cannot set operator.principal: {error}"))?;
    replace(&file, &text).map_err(|error| format!("cannot write {}: {error}", file.display()))?;
    Ok(Outcome::Fixed(vec![file]))
}

fn user_file(context: &Context) -> PathBuf {
    context.roots.config.join(USER_FILE)
}

/// Reads the user file at `file` and runs `eawf config check` over it.
///
/// # Errors
///
/// Returns the I/O error of a file that exists but cannot be read.
fn read(file: &Path) -> io::Result<Found> {
    let text = match fs::read_to_string(file) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Found::Absent),
        Err(error) => return Err(error),
    };
    let label = file.display().to_string();
    let inputs = LayerInputs {
        user: Some(LayerText {
            file: &label,
            text: &text,
        }),
        ..LayerInputs::default()
    };
    let findings = match verbs::check(&CATALOGUE, &inputs).document {
        Ok(envelope) => envelope.result,
        Err(refusal) => {
            let messages: Vec<&str> = refusal.errors.iter().map(|e| e.message.as_str()).collect();
            return Ok(Found::Invalid(messages.join("; ")));
        }
    };
    if !findings.findings.is_empty() {
        return Ok(Found::Invalid(
            findings.to_string().trim_end().replace('\n', "; "),
        ));
    }
    let principal = load::layers(&CATALOGUE, &inputs)
        .ok()
        .and_then(|layers| layers.user)
        .and_then(|user| user.model.operator)
        .and_then(|operator| operator.principal);
    Ok(Found::Valid { text, principal })
}

/// The principal a new identity takes: the one the 0.7.4 user file names,
/// when it names a principal key, else the first.
fn principal(context: &Context) -> String {
    let legacy = context
        .user
        .home
        .join(".config")
        .join("eawf")
        .join("config.yaml");
    fs::read_to_string(&legacy)
        .ok()
        .and_then(|text| yaml::from_str::<Map<String, Value>>("config.yaml (user)", &text).ok())
        .and_then(|mapping| {
            mapping
                .get("operator")?
                .get("principal")?
                .as_str()?
                .parse::<OperatorKey>()
                .ok()
        })
        .map_or_else(|| FIRST_PRINCIPAL.to_owned(), |key| key.as_str().to_owned())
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
