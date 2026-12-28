//! The `eawf setup` checklist: one item per thing a machine needs, each
//! checked first, then fixed through its one question where it asks one.
//! It needs no hub.
//!
//! An item plugs in from its own module through [`Item`]: `item()`
//! returns its id, its check and, when it can fix what it finds, its
//! [`Fix`]. A module whose item this build does not hold returns `None`,
//! so the item has no row. Every file a fix writes is recorded in the hub
//! home's `setup.json`.

mod accounts;
mod binary;
pub mod claude_token;
mod config;
mod git;
mod hub;
mod jail;
mod legacy;
mod node;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use eawf_layout::{User, UserRoots};
use eawf_model::seal::{UtcTimestamp, Version};
use eawf_model::setup::{
    SetupAction, SetupEnvelope, SetupQuestion, SetupRecord, SetupRow, SetupStatus, SetupWritten,
};

/// The record of written files, in the hub home.
pub const SETUP_FILE: &str = "setup.json";

/// What every check and fix reads: the selected instance and its roots,
/// this binary and the `PATH` it was started with.
#[derive(Debug, Clone)]
pub struct Context {
    /// The selected instance's name.
    pub instance: String,
    /// The running binary's version.
    pub version: Version,
    /// The user whose machine is set up.
    pub user: User,
    /// The selected instance's roots.
    pub roots: UserRoots,
    /// The running binary, absolute.
    pub exe: PathBuf,
    /// The folder of the running binary.
    pub bin_dir: PathBuf,
    /// The value of `PATH`; `None` when it is unset.
    pub path: Option<OsString>,
}

impl Context {
    /// Returns the folders of `PATH`, in search order.
    #[must_use]
    pub fn path_dirs(&self) -> Vec<PathBuf> {
        self.path
            .as_deref()
            .map(|path| std::env::split_paths(path).collect())
            .unwrap_or_default()
    }

    /// Returns the first file named `program` (with the platform's
    /// executable suffix) in a folder of `PATH`; `None` when no folder
    /// holds one.
    #[must_use]
    pub fn first_on_path(&self, program: &str) -> Option<PathBuf> {
        let name = format!("{program}{}", std::env::consts::EXE_SUFFIX);
        self.path_dirs()
            .into_iter()
            .map(|dir| dir.join(&name))
            .find(|file| file.is_file())
    }
}

/// Whether `a` and `b` name the same file or folder: equal after
/// resolving links, or equal as written when either does not resolve.
fn same_path(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

/// One checklist item.
#[derive(Debug, Clone, Copy)]
pub struct Item {
    /// The item id, such as `git`.
    pub id: &'static str,
    /// Checks the machine; it changes nothing.
    pub check: fn(&Context) -> Check,
    /// How the item fixes what it finds; `None` for an item that only
    /// reports.
    pub fix: Option<Fix>,
}

/// What a check found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// The item's state.
    pub status: SetupStatus,
    /// What was found.
    pub detail: String,
    /// The exact command or action that fixes the item, if one is.
    pub fix: Option<String>,
    /// The question to ask; only an item with a [`Fix`] asks one, and its
    /// option ids are among [`Fix::options`].
    pub question: Option<SetupQuestion>,
}

/// How an item applies an answer to its question.
#[derive(Debug, Clone, Copy)]
pub struct Fix {
    /// Every option id the item's question can offer; `--answer` accepts
    /// only these.
    pub options: &'static [&'static str],
    /// Applies the option with this id, one of [`Fix::options`].
    ///
    /// # Errors
    ///
    /// Returns what failed, in one sentence; the item then changes
    /// nothing.
    pub apply: fn(&Context, &str) -> Result<Outcome, String>,
}

/// What applying an answer did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The item is fixed; these files were written, each absolute.
    Fixed(Vec<PathBuf>),
    /// The answer chose to change nothing.
    Declined,
}

/// Returns the items this build holds, in checklist order.
#[must_use]
pub fn items() -> Vec<Item> {
    [
        Some(binary::item()),
        Some(legacy::item()),
        Some(git::item()),
        config::item(),
        accounts::item(),
        node::item(),
        jail::item(),
        jail::proxy(),
        hub::item(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// Runs the checklist `items` and returns the rows to print.
///
/// Each item is checked. An item with a [`Fix`] whose check asks a
/// question takes the option `answers` maps its id to, else the one `ask`
/// returns; with neither, or under `plan`, its action is
/// [`SetupAction::Planned`]. An applied option checks the item again, so
/// its row shows the state after the fix, and records each file it wrote
/// in the hub home's [`SETUP_FILE`]. `plan` writes nothing.
///
/// `answers` maps item ids to option ids, each already checked against
/// the item's [`Fix::options`]; `ask` asks the operator one question and
/// returns an option id of it, or `None` to leave it unanswered.
///
/// # Errors
///
/// Returns the I/O error of a [`SETUP_FILE`] that cannot be read, parsed
/// or written.
pub fn run(
    context: &Context,
    items: &[Item],
    answers: &BTreeMap<String, String>,
    plan: bool,
    ask: &mut dyn FnMut(&SetupQuestion) -> Option<String>,
) -> io::Result<SetupEnvelope> {
    let mut rows = Vec::with_capacity(items.len());
    for item in items {
        let check = (item.check)(context);
        let outcome = match (&item.fix, &check.question) {
            (Some(fix), Some(question)) if !plan => answers
                .get(item.id)
                .cloned()
                .or_else(|| ask(question))
                .map(|option| (fix.apply)(context, &option)),
            _ => None,
        };
        let row = match outcome {
            None => {
                let asks = item.fix.is_some() && check.question.is_some();
                let action = if asks {
                    SetupAction::Planned
                } else {
                    SetupAction::None
                };
                row(item, check, action)
            }
            Some(Ok(Outcome::Declined)) => row(item, check, SetupAction::Declined),
            Some(Ok(Outcome::Fixed(written))) => {
                record(
                    &context.roots.hub_home,
                    &context.version,
                    item.id,
                    &written,
                    &now()?,
                )?;
                row(item, (item.check)(context), SetupAction::Fixed)
            }
            Some(Err(error)) => {
                let mut row = row(item, check, SetupAction::Failed);
                row.detail = error;
                row
            }
        };
        rows.push(row);
    }
    let next = next(&rows);
    Ok(SetupEnvelope {
        instance: context.instance.clone(),
        version: context.version.clone(),
        rows,
        next,
    })
}

fn row(item: &Item, check: Check, action: SetupAction) -> SetupRow {
    SetupRow {
        item: item.id.to_owned(),
        status: check.status,
        detail: check.detail,
        fix: check.fix,
        question: check.question,
        action,
    }
}

/// Returns the next command: the fix of the first missing row, then the
/// answer the first planned row waits for, then `eawf init`.
fn next(rows: &[SetupRow]) -> String {
    if let Some(row) = rows.iter().find(|row| row.status == SetupStatus::Missing) {
        return row.fix.clone().unwrap_or_else(|| "eawf setup".to_owned());
    }
    if let Some(row) = rows.iter().find(|row| row.action == SetupAction::Planned) {
        let options: Vec<&str> = row
            .question
            .iter()
            .flat_map(|question| &question.options)
            .map(|option| option.id.as_str())
            .collect();
        return format!(
            "eawf setup --answer {}= followed by one of {}",
            row.item,
            options.join(", ")
        );
    }
    "cd <your repository> && eawf init".to_owned()
}

/// Returns the current time as RFC 3339 in UTC, to the second.
fn now() -> io::Result<UtcTimestamp> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_secs();
    eawf_layout::civil::rfc3339_seconds(seconds)
        .parse()
        .map_err(io::Error::other)
}

/// Records that `item` wrote the files `written` at `at` in
/// `<hub_home>/setup.json` under `version`: one row per path, a path
/// already recorded keeping its place with the new item and time. A
/// missing record or hub home is created; the file is replaced whole by a
/// rename, so a reader never sees half of it.
///
/// # Errors
///
/// Returns the I/O error of a record that cannot be read or written, and
/// one of kind [`io::ErrorKind::InvalidData`] for a record that does not
/// parse.
pub fn record(
    hub_home: &Path,
    version: &Version,
    item: &str,
    written: &[PathBuf],
    at: &UtcTimestamp,
) -> io::Result<()> {
    let file = hub_home.join(SETUP_FILE);
    let mut record = match fs::read(&file) {
        Ok(bytes) => serde_json::from_slice::<SetupRecord>(&bytes)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => SetupRecord {
            version: version.clone(),
            written: Vec::new(),
        },
        Err(error) => return Err(error),
    };
    record.version = version.clone();
    for path in written {
        let row = SetupWritten {
            item: item.to_owned(),
            path: path.clone(),
            at: at.clone(),
        };
        match record.written.iter_mut().find(|row| row.path == *path) {
            Some(found) => *found = row,
            None => record.written.push(row),
        }
    }
    let mut text = serde_json::to_string_pretty(&record).map_err(io::Error::other)?;
    text.push('\n');
    fs::create_dir_all(hub_home)?;
    let partial = hub_home.join(format!(".{SETUP_FILE}.partial"));
    fs::write(&partial, text)?;
    fs::rename(&partial, file)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;

    use eawf_layout::{Instance, System, User};
    use eawf_model::setup::{SetupAction, SetupOption, SetupQuestion, SetupRecord, SetupStatus};
    use tempfile::TempDir;

    use super::{Check, Context, Fix, Item, Outcome, SETUP_FILE, run};

    /// The file the test item writes, in the hub home.
    const FILE: &str = "item.txt";

    fn context(home: &TempDir) -> Context {
        let user = User {
            system: System::host(),
            env: [("EAWF_HOME", home.path())].into_iter().collect(),
            home: home.path().to_path_buf(),
        };
        let roots = user.roots(&Instance::parse("test").unwrap());
        Context {
            instance: "test".to_owned(),
            version: "0.1.0-dev.6".parse().unwrap(),
            user,
            roots,
            exe: home.path().join("eawf"),
            bin_dir: home.path().to_path_buf(),
            path: None,
        }
    }

    /// Missing until its file exists, asking whether to write it.
    fn check(context: &Context) -> Check {
        if context.roots.hub_home.join(FILE).exists() {
            return Check {
                status: SetupStatus::Ok,
                detail: "written".to_owned(),
                fix: None,
                question: None,
            };
        }
        let option = |id: &str, recommended| SetupOption {
            id: id.to_owned(),
            label: id.to_owned(),
            recommended,
        };
        Check {
            status: SetupStatus::Missing,
            detail: "not written".to_owned(),
            fix: Some("eawf setup --answer item=write".to_owned()),
            question: Some(SetupQuestion {
                id: "item".to_owned(),
                text: "Write it?".to_owned(),
                options: vec![
                    option("write", true),
                    option("skip", false),
                    option("fail", false),
                ],
            }),
        }
    }

    fn apply(context: &Context, option: &str) -> Result<Outcome, String> {
        match option {
            "write" => {
                let file = context.roots.hub_home.join(FILE);
                fs::write(&file, "x").map_err(|error| error.to_string())?;
                Ok(Outcome::Fixed(vec![file]))
            }
            "skip" => Ok(Outcome::Declined),
            _ => Err("the write was refused".to_owned()),
        }
    }

    const ITEM: Item = Item {
        id: "item",
        check,
        fix: Some(Fix {
            options: &["write", "skip", "fail"],
            apply,
        }),
    };

    fn answer(option: &str) -> BTreeMap<String, String> {
        BTreeMap::from([("item".to_owned(), option.to_owned())])
    }

    #[test]
    fn run_applies_an_answer_rechecks_the_item_and_records_its_file() {
        let home = TempDir::new().unwrap();
        let context = context(&home);
        let envelope = run(&context, &[ITEM], &answer("write"), false, &mut |_| None).unwrap();
        let row = &envelope.rows[0];
        assert_eq!(
            (row.status, row.action),
            (SetupStatus::Ok, SetupAction::Fixed)
        );
        assert_eq!(row.detail, "written");
        assert_eq!(envelope.next, "cd <your repository> && eawf init");
        let record: SetupRecord =
            serde_json::from_slice(&fs::read(home.path().join(SETUP_FILE)).unwrap()).unwrap();
        assert_eq!(record.version, context.version);
        assert_eq!(record.written.len(), 1);
        assert_eq!(record.written[0].item, "item");
        assert_eq!(record.written[0].path, home.path().join(FILE));

        // Fixed, the item asks nothing on a rerun.
        let envelope = run(&context, &[ITEM], &answer("write"), false, &mut |_| None).unwrap();
        assert_eq!(envelope.rows[0].action, SetupAction::None);
    }

    #[test]
    fn run_under_plan_asks_nothing_and_writes_nothing() {
        let home = TempDir::new().unwrap();
        let mut asked = 0;
        let envelope = run(
            &context(&home),
            &[ITEM],
            &answer("write"),
            true,
            &mut |_| {
                asked += 1;
                None
            },
        )
        .unwrap();
        assert_eq!(asked, 0);
        let row = &envelope.rows[0];
        assert_eq!(
            (row.status, row.action),
            (SetupStatus::Missing, SetupAction::Planned)
        );
        assert!(row.question.is_some());
        assert_eq!(envelope.next, "eawf setup --answer item=write");
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }

    #[test]
    fn run_asks_without_an_answer_and_plans_a_question_left_unanswered() {
        let home = TempDir::new().unwrap();
        let context = context(&home);
        let mut asked = Vec::new();
        let envelope = run(
            &context,
            &[ITEM],
            &BTreeMap::new(),
            false,
            &mut |question| {
                asked.push(question.id.clone());
                None
            },
        )
        .unwrap();
        assert_eq!(asked, ["item"]);
        assert_eq!(envelope.rows[0].action, SetupAction::Planned);

        let envelope = run(&context, &[ITEM], &BTreeMap::new(), false, &mut |_| {
            Some("skip".to_owned())
        })
        .unwrap();
        let row = &envelope.rows[0];
        assert_eq!(
            (row.status, row.action),
            (SetupStatus::Missing, SetupAction::Declined)
        );
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }

    #[test]
    fn run_marks_a_failed_fix_with_its_error_and_records_nothing() {
        let home = TempDir::new().unwrap();
        let envelope = run(
            &context(&home),
            &[ITEM],
            &answer("fail"),
            false,
            &mut |_| None,
        )
        .unwrap();
        let row = &envelope.rows[0];
        assert_eq!(
            (row.status, row.action),
            (SetupStatus::Missing, SetupAction::Failed)
        );
        assert_eq!(row.detail, "the write was refused");
        assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    }
}
