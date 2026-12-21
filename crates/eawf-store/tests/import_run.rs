//! The import run over 0.7.4 fixture trees: the shadow import that replaces
//! its folder whole and leaves its source untouched, the journal and
//! receipt kept per generation with a resume after the last done step, the
//! refused starts that write nothing, and the dry run.
//!
//! Each test unpacks its archive into a temporary folder and edits only
//! that copy. A test that needs another home, plugin cache or daemon
//! runtime folder runs itself again in a child process with those
//! variables set, because the import reads them from the process
//! environment once. Literals that would read as personal data are joined
//! at run time, so this file holds none.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::ffi::OsStr;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use eawf_layout::{Instance, Repo};
use eawf_model::error::{ErrorCode, ExitCode};
use eawf_store::import::journal::{JournalRow, Status, Step};
use eawf_store::import::receipt::{Destination, Mode, Receipt, ReceiptFile, Transform};
use eawf_store::import::run::{Action, ActionKind};
use eawf_store::import::{ImportError, Options, Outcome, run};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/legacy");

/// The variable that marks a child process and names its scratch folder.
const CHILD: &str = "EAWF_IMPORT_RUN_CHILD";

/// The generation ids of the fixtures.
const F2_GENERATION: &str = "gen-5b0ad9062b04c597";
const F4_GENERATION: &str = "gen-adce8c75de2133c9";
const F5_GENERATION: &str = "gen-ca819f3245bf71a8";

/// An unpacked copy of one fixture tree and a hub home beside it.
struct Tree {
    root: PathBuf,
    hub: PathBuf,
    instance: Instance,
    _dir: TempDir,
}

impl Tree {
    fn unpack(name: &str) -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("repo");
        let hub = dir.path().join("hub");
        fs::create_dir_all(&root)?;
        fs::create_dir_all(&hub)?;
        let archive = File::open(Path::new(FIXTURES).join(format!("{name}.tar.gz")))?;
        tar::Archive::new(flate2::read::GzDecoder::new(archive)).unpack(&root)?;
        Ok(Self {
            root,
            hub,
            instance: Instance::parse("default")?,
            _dir: dir,
        })
    }

    /// Makes the tree a git repository on `branch`, committing every file
    /// when `commit` is set.
    fn git_init(&self, branch: &str, commit: bool) -> TestResult {
        git(&self.root, &["init", "-q", "-b", branch])?;
        if commit {
            git(&self.root, &["add", "-A"])?;
            git(&self.root, &["commit", "-q", "-m", "root"])?;
        }
        Ok(())
    }

    fn options(&self) -> Options {
        Options {
            repo: self.root.clone(),
            from: None,
            shadow: false,
            dry_run: false,
            // The tests that do not prove the old-client check keep the
            // user's own plugin cache out of the result.
            allow_old_clients: true,
            hub_home: self.hub.clone(),
            instance: self.instance.clone(),
        }
    }

    fn shadow_options(&self) -> Options {
        Options {
            shadow: true,
            ..self.options()
        }
    }

    /// Replaces `from` by `to` in every JSON file under `.ea/`.
    fn rename(&self, from: &str, to: &str) -> TestResult {
        for path in files(&self.root.join(".ea"))? {
            let is_json = path
                .extension()
                .is_some_and(|ext| ext == "json" || ext == "jsonl");
            if is_json {
                let text = fs::read_to_string(&path)?;
                if text.contains(from) {
                    fs::write(&path, text.replace(from, to))?;
                }
            }
        }
        Ok(())
    }
}

/// Runs git in `dir` with no global or system configuration and a fixed
/// identity.
fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let null = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let email = ["fixture", "example.invalid"].join("@");
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", null)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "fixture")
        .env("GIT_AUTHOR_EMAIL", &email)
        .env("GIT_COMMITTER_NAME", "fixture")
        .env("GIT_COMMITTER_EMAIL", &email)
        .output()?;
    if !output.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// Every file under `dir`, recursively, in path order; an absent folder
/// has none.
fn files(dir: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut found = Vec::new();
    if !dir.exists() {
        return Ok(found);
    }
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(files(&path)?);
        } else {
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The sha256 of every file under `dir` but its lock files, which are
/// empty and which a test may hold locked, and Windows refuses to read a
/// locked file.
fn digests(dir: &Path) -> Result<BTreeMap<PathBuf, String>, Box<dyn Error>> {
    files(dir)?
        .into_iter()
        .filter(|path| path.extension() != Some(OsStr::new("lock")))
        .map(|path| Ok((sha256(&fs::read(&path)?), path)))
        .map(|pair: Result<_, Box<dyn Error>>| pair.map(|(digest, path)| (path, digest)))
        .collect()
}

/// The length and modification time of every file under `dir`.
fn stamps(dir: &Path) -> Result<BTreeMap<PathBuf, (u64, SystemTime)>, Box<dyn Error>> {
    files(dir)?
        .into_iter()
        .map(|path| {
            let meta = fs::metadata(&path)?;
            Ok((path, (meta.len(), meta.modified()?)))
        })
        .collect()
}

fn imported(outcome: Outcome) -> Result<Receipt, Box<dyn Error>> {
    match outcome {
        Outcome::Imported(receipt) => Ok(*receipt),
        other @ (Outcome::AlreadyMigrated | Outcome::Planned(_)) => {
            Err(format!("expected an import, got {other:?}").into())
        }
    }
}

fn planned(outcome: Outcome) -> Result<Vec<Action>, Box<dyn Error>> {
    match outcome {
        Outcome::Planned(actions) => Ok(actions),
        other @ (Outcome::AlreadyMigrated | Outcome::Imported(_)) => {
            Err(format!("expected a dry run, got {other:?}").into())
        }
    }
}

fn refusal(result: Result<Outcome, ImportError>) -> Result<ImportError, Box<dyn Error>> {
    match result {
        Err(error) => Ok(error),
        Ok(outcome) => Err(format!("expected a refusal, got {outcome:?}").into()),
    }
}

/// The seal files directly in `dir`'s `.ea/state/`, by file name.
fn seal_names(root: &Path) -> Result<BTreeSet<String>, Box<dyn Error>> {
    Ok(fs::read_dir(root.join(".ea").join("state"))?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<BTreeSet<String>, Box<dyn Error>>>()?
        .into_iter()
        .filter(|name| name.starts_with("MLS-") && name.ends_with(".json"))
        .collect())
}

/// The journal rows of `root`.
fn journal(root: &Path) -> Result<Vec<JournalRow>, Box<dyn Error>> {
    let path = root
        .join(".ea")
        .join("local")
        .join("runtime")
        .join("import")
        .join("journal.jsonl");
    fs::read_to_string(path)?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

fn receipt_file(root: &Path) -> Result<ReceiptFile, Box<dyn Error>> {
    let path = root
        .join(".ea")
        .join("local")
        .join("runtime")
        .join("import")
        .join("receipt.json");
    Ok(serde_json::from_str(&fs::read_to_string(path)?)?)
}

/// The child process's scratch folder, or `None` in the parent.
fn child_dir() -> Option<PathBuf> {
    std::env::var_os(CHILD).map(PathBuf::from)
}

/// Runs the test `name` again in a child process whose home, Claude
/// folder and runtime folder lie in a scratch folder of its own, and
/// asserts that it passed.
fn in_child(name: &str) -> TestResult {
    let dir = tempfile::tempdir()?;
    let home = dir.path().join("home");
    fs::create_dir_all(&home)?;
    let output = Command::new(std::env::current_exe()?)
        .args([name, "--exact", "--nocapture", "--test-threads", "1"])
        .env(CHILD, dir.path())
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("XDG_RUNTIME_DIR", dir.path().join("run"))
        .env("CLAUDE_CONFIG_DIR", dir.path().join("claude"))
        .output()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "child {name}: {}\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Asserts that a refused start wrote nothing: `.ea/` holds the files it
/// held, byte for byte, and the hub home is empty.
fn assert_unwritten(tree: &Tree, before: &BTreeMap<PathBuf, String>) -> TestResult {
    assert_eq!(&digests(&tree.root.join(".ea"))?, before);
    assert!(files(&tree.hub)?.is_empty(), "the hub home stays empty");
    Ok(())
}

// Shadow import.

#[test]
fn import_shadow_replaces_its_folder_whole_and_leaves_the_source_untouched() -> TestResult {
    let tree = Tree::unpack("F5")?;
    tree.git_init("main", true)?;
    let source_digests = digests(&tree.root.join(".ea"))?;
    let source_status = git(&tree.root, &["status", "--porcelain"])?;

    let receipt = imported(run(&tree.shadow_options())?)?;
    let live = tree.hub.join("shadow").join("EAWF");
    assert_eq!(receipt.import, F5_GENERATION);
    assert_eq!(receipt.mode, Mode::Shadow);
    assert!(receipt.staged.is_empty());
    assert!(receipt.at.is_some());
    // F5 holds three COMPLETED Milestones.
    let milestones = receipt.counts["milestone"];
    assert_eq!(
        (
            milestones.source,
            milestones.written,
            milestones.destination
        ),
        (3, 3, Destination::Seal)
    );
    assert_eq!(
        seal_names(&live)?,
        ["MLS-0100.json", "MLS-0105.json", "MLS-0110.json"]
            .map(str::to_owned)
            .into(),
    );
    let release_rows = receipt
        .sources
        .iter()
        .find(|source| source.path == ".ea/store/release_record.jsonl")
        .map(|source| source.rows);
    assert_eq!(release_rows, Some(87));
    assert_eq!(receipt_file(&live)?.imports, vec![receipt.clone()]);
    assert!(live.join(".ea").join("config.toml").is_file());
    assert!(live.join(".ea").join("rules.yaml").is_file());
    // The last release is a legacy record named in the receipt; the
    // release cache folder belongs to the hub.
    assert_eq!(receipt.release.as_deref(), Some("0.7.3"));
    assert!(!live.join(".ea").join("local").join("release").exists());
    assert!(
        !live
            .join(".ea")
            .join("local")
            .join("runtime")
            .join("writer.lock")
            .exists()
    );

    // A marker in the first folder shows the second run replaced it whole.
    let marker = live.join("marker");
    fs::write(&marker, "first run")?;
    imported(run(&tree.shadow_options())?)?;
    assert!(!marker.exists());
    let shadows: Vec<_> = fs::read_dir(tree.hub.join("shadow"))?
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<Result<_, _>>()?;
    assert_eq!(shadows, vec![OsStr::new("EAWF").to_owned()]);
    let leftovers: Vec<_> = fs::read_dir(tree.hub.join("scratch"))?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    assert!(
        leftovers.iter().all(|name| !name.starts_with("shadow-")),
        "{leftovers:?}"
    );

    assert_eq!(digests(&tree.root.join(".ea"))?, source_digests);
    assert_eq!(git(&tree.root, &["status", "--porcelain"])?, source_status);
    Ok(())
}

#[test]
fn import_shadow_stopped_by_the_leak_gate_keeps_the_previous_folder() -> TestResult {
    let tree = Tree::unpack("F2")?;
    imported(run(&tree.shadow_options())?)?;
    let live = tree.hub.join("shadow").join("PRFB");
    let previous = digests(&live)?;

    let home_path = ["", "home", "someone", "notes"].join("/");
    fs::write(
        tree.root.join(".ea").join("rules.yaml"),
        format!("# notes kept in {home_path}\n"),
    )?;
    let error = refusal(run(&tree.shadow_options()))?;
    assert!(
        matches!(&error, ImportError::Leak { findings } if findings == &[".ea/rules.yaml:1"]),
        "{error}"
    );
    assert_eq!(error.exit(), ExitCode::InternalError);
    assert_eq!(digests(&live)?, previous);
    let build = tree.hub.join("scratch").join("shadow-PRFB");
    let last = journal(&build)?
        .pop()
        .ok_or("the journal names the failure")?;
    assert_eq!((last.step, last.status), (Step::Gate, Status::Failed));
    Ok(())
}

// Journal and receipt per generation.

#[test]
fn import_journal_keeps_rows_and_receipt_elements_per_generation_and_resumes_the_last_step()
-> TestResult {
    let repo = Tree::unpack("F2")?;
    repo.git_init("feature/import", true)?;
    let first = imported(run(&repo.options())?)?;
    assert_eq!(
        (first.import.as_str(), first.mode),
        (F2_GENERATION, Mode::Convert)
    );

    // The import commit leaves a managed tree.
    git(
        &repo.root,
        &["commit", "-q", "-m", "state: import the fresh tree"],
    )?;
    // The second generation, its keys moved off the first tree's.
    let legacy = Tree::unpack("F4")?;
    legacy.rename("MLS-0001", "MLS-0201")?;
    legacy.rename("BAT-0001", "BAT-0201")?;
    let merge = Options {
        from: Some(legacy.root.clone()),
        ..repo.options()
    };
    let second = imported(run(&merge)?)?;
    assert_eq!(
        (
            second.import.as_str(),
            second.mode,
            second.from_generation.as_deref()
        ),
        (F4_GENERATION, Mode::Merge, Some(F4_GENERATION))
    );

    let rows = journal(&repo.root)?;
    let imports: BTreeSet<&str> = rows.iter().map(|row| row.import.as_str()).collect();
    assert_eq!(imports, [F2_GENERATION, F4_GENERATION].into());
    let receipt = receipt_file(&repo.root)?;
    assert_eq!(receipt.imports, vec![first, second.clone()]);

    // A rerun with the last row deleted repeats that step only; the
    // staged merge is committed first, as step 0 refuses staged changes.
    git(
        &repo.root,
        &[
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "state: import the 0.7 tree",
        ],
    )?;
    let path = repo
        .root
        .join(".ea")
        .join("local")
        .join("runtime")
        .join("import")
        .join("journal.jsonl");
    let mut lines: Vec<String> = fs::read_to_string(&path)?
        .lines()
        .map(str::to_owned)
        .collect();
    let deleted: JournalRow = serde_json::from_str(&lines.pop().ok_or("rows")?)?;
    assert_eq!((deleted.step, deleted.status), (Step::Gate, Status::Done));
    fs::write(
        &path,
        lines
            .iter()
            .map(|line| format!("{line}\n"))
            .collect::<String>(),
    )?;
    let kept = lines.len();
    let rerun = imported(run(&merge)?)?;
    let added: Vec<(String, Step, Status)> = journal(&repo.root)?
        .into_iter()
        .skip(kept)
        .map(|row| (row.import, row.step, row.status))
        .collect();
    assert_eq!(
        added,
        vec![
            (F4_GENERATION.to_owned(), Step::Gate, Status::Started),
            (F4_GENERATION.to_owned(), Step::Gate, Status::Done),
        ]
    );
    let receipt = receipt_file(&repo.root)?;
    assert_eq!(receipt.imports.len(), 2);
    assert_eq!(receipt.imports[1], rerun);
    assert_eq!(rerun.sources, second.sources);
    Ok(())
}

// Refused starts.

#[test]
fn import_preconditions_refuse_a_linked_worktree() -> TestResult {
    let tree = Tree::unpack("F2")?;
    tree.git_init("feature/import", true)?;
    let linked = tree.root.with_file_name("linked");
    git(
        &tree.root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feature/linked",
            linked.to_str().ok_or("path")?,
        ],
    )?;
    let before = digests(&tree.root.join(".ea"))?;
    let linked_before = digests(&linked.join(".ea"))?;
    let error = refusal(run(&Options {
        repo: linked.clone(),
        ..tree.options()
    }))?;
    assert!(
        matches!(error, ImportError::LinkedWorktree { .. }),
        "{error}"
    );
    assert_eq!(error.code(), Some(ErrorCode::LinkedWorktree));
    assert_eq!(error.exit(), ExitCode::ValidationError);
    assert_unwritten(&tree, &before)?;
    assert_eq!(digests(&linked.join(".ea"))?, linked_before);

    // A shadow source in a linked worktree is refused the same way.
    let error = refusal(run(&Options {
        repo: linked,
        ..tree.shadow_options()
    }))?;
    assert!(
        matches!(error, ImportError::LinkedWorktree { .. }),
        "{error}"
    );
    assert_unwritten(&tree, &before)?;
    Ok(())
}

#[test]
fn import_preconditions_refuse_a_protected_branch() -> TestResult {
    let tree = Tree::unpack("F2")?;
    tree.git_init("dev", false)?;
    let before = digests(&tree.root.join(".ea"))?;
    let error = refusal(run(&tree.options()))?;
    assert!(
        matches!(&error, ImportError::ProtectedBranch { branch } if branch == "dev"),
        "{error}"
    );
    assert_eq!(error.exit(), ExitCode::ValidationError);
    assert_unwritten(&tree, &before)
}

#[test]
fn import_preconditions_refuse_a_bound_hub_naming_repo_remove() -> TestResult {
    let tree = Tree::unpack("F2")?;
    tree.git_init("feature/import", false)?;
    let runtime = tree.root.join(".ea").join("local").join("runtime");
    fs::create_dir_all(&runtime)?;

    let owner = runtime.join("owner.json");
    fs::write(&owner, "{}\n")?;
    let before = digests(&tree.root.join(".ea"))?;
    let error = refusal(run(&tree.options()))?;
    assert!(matches!(error, ImportError::HubRunning { .. }), "{error}");
    assert!(error.to_string().contains("eawf repo remove"), "{error}");
    assert_eq!(error.exit(), ExitCode::DaemonUnreachable);
    assert_unwritten(&tree, &before)?;
    fs::remove_file(&owner)?;

    let lock = File::create(runtime.join("writer.lock"))?;
    lock.lock()?;
    let before = digests(&tree.root.join(".ea"))?;
    let error = refusal(run(&tree.options()))?;
    assert!(matches!(error, ImportError::HubRunning { .. }), "{error}");
    assert!(error.to_string().contains("eawf repo remove"), "{error}");
    assert_eq!(error.exit(), ExitCode::DaemonUnreachable);
    assert_unwritten(&tree, &before)?;
    drop(lock);
    Ok(())
}

#[test]
fn import_preconditions_refuse_a_bound_07_daemon() -> TestResult {
    let Some(dir) = child_dir() else {
        return in_child("import_preconditions_refuse_a_bound_07_daemon");
    };
    let tree = Tree::unpack("F2")?;
    tree.git_init("feature/import", false)?;
    // Where 0.7.4 keeps the runtime folder of the daemon of this tree.
    let base = if cfg!(target_os = "linux") {
        dir.join("run").join("eawfd")
    } else {
        dir.join("home").join(".eawfd")
    };
    let ea = Repo::without_verbatim_prefix(fs::canonicalize(tree.root.join(".ea"))?);
    let key = sha256(ea.join("state.json").to_string_lossy().as_bytes());
    let folder = base.join("trees").join(&key[..16]);
    fs::create_dir_all(&folder)?;
    let lock = File::create(folder.join("eawfd.lock"))?;
    lock.lock()?;

    let before = digests(&tree.root.join(".ea"))?;
    for options in [tree.options(), tree.shadow_options()] {
        let error = refusal(run(&options))?;
        assert!(matches!(error, ImportError::HubRunning { .. }), "{error}");
        assert!(error.to_string().contains("eawf daemon stop"), "{error}");
        assert_eq!(error.exit(), ExitCode::DaemonUnreachable);
        assert_unwritten(&tree, &before)?;
    }
    drop(lock);
    // The daemon gone, the same tree imports.
    imported(run(&tree.options())?)?;
    Ok(())
}

#[test]
fn import_preconditions_refuse_an_old_plugin_unless_allowed() -> TestResult {
    let Some(dir) = child_dir() else {
        return in_child("import_preconditions_refuse_an_old_plugin_unless_allowed");
    };
    let cache = dir
        .join("claude")
        .join("plugins")
        .join("cache")
        .join("eawf")
        .join("eawf");
    for version in ["0.7.3", "0.7.4"] {
        fs::create_dir_all(cache.join(version))?;
    }
    let tree = Tree::unpack("F2")?;
    tree.git_init("feature/import", false)?;
    let before = digests(&tree.root.join(".ea"))?;
    let strict = Options {
        allow_old_clients: false,
        ..tree.options()
    };
    let error = refusal(run(&strict))?;
    assert!(
        matches!(&error, ImportError::OldClient { version, .. } if version == "0.7.3"),
        "{error}"
    );
    assert_eq!(error.code(), Some(ErrorCode::OldClient));
    assert_eq!(error.exit(), ExitCode::ValidationError);
    assert_unwritten(&tree, &before)?;

    let allowed = Options {
        dry_run: true,
        ..tree.options()
    };
    assert!(!planned(run(&allowed)?)?.is_empty());
    assert_unwritten(&tree, &before)
}

#[test]
fn import_preconditions_refuse_from_together_with_shadow() -> TestResult {
    let tree = Tree::unpack("F2")?;
    let legacy = Tree::unpack("F4")?;
    let before = digests(&tree.root.join(".ea"))?;
    let error = refusal(run(&Options {
        from: Some(legacy.root.clone()),
        ..tree.shadow_options()
    }))?;
    assert!(
        matches!(&error, ImportError::Usage(text) if text == "--from and --shadow exclude each other"),
        "{error}"
    );
    assert_eq!(error.exit(), ExitCode::UserError);
    assert_unwritten(&tree, &before)
}

#[test]
fn import_preconditions_refuse_a_from_tree_that_is_the_repository_or_managed() -> TestResult {
    let tree = Tree::unpack("F2")?;
    tree.git_init("feature/import", false)?;
    let before = digests(&tree.root.join(".ea"))?;
    let error = refusal(run(&Options {
        from: Some(tree.root.join(".ea")),
        ..tree.options()
    }))?;
    assert!(
        matches!(&error, ImportError::Usage(text) if text == "--from names the repository being imported"),
        "{error}"
    );
    assert_unwritten(&tree, &before)?;

    let managed = tempfile::tempdir()?;
    fs::create_dir_all(managed.path().join(".ea").join("state"))?;
    let error = refusal(run(&Options {
        from: Some(managed.path().to_path_buf()),
        ..tree.options()
    }))?;
    assert!(
        matches!(&error, ImportError::Usage(text) if text.starts_with("--from needs a 0.7 tree: ") && text.ends_with("is Managed")),
        "{error}"
    );
    assert_eq!(error.exit(), ExitCode::UserError);
    assert_unwritten(&tree, &before)
}

// Dry run and committed size.

#[test]
fn import_dry_run_lists_every_action_and_writes_nothing() -> TestResult {
    let tree = Tree::unpack("F5")?;
    tree.git_init("feature/import", false)?;
    let before = stamps(&tree.root.join(".ea"))?;
    let actions = planned(run(&Options {
        dry_run: true,
        ..tree.options()
    })?)?;

    assert_eq!(stamps(&tree.root.join(".ea"))?, before);
    assert!(
        files(&tree.hub)?.is_empty(),
        "the dry run's folder is deleted"
    );
    assert!(
        actions
            .iter()
            .all(|action| !action.from.is_empty() && !action.to.is_empty())
    );
    let writes = |step: Step| -> BTreeSet<String> {
        actions
            .iter()
            .filter(|action| action.step == step && action.action == ActionKind::Write)
            .map(|action| action.to.clone())
            .collect()
    };
    assert!(
        ["MLS-0100", "MLS-0105", "MLS-0110"]
            .iter()
            .all(|key| writes(Step::Seals).contains(&format!(".ea/state/{key}.json"))),
        "{actions:?}"
    );
    assert!(writes(Step::Seals).contains(".ea/state/decisions.jsonl"));
    assert!(writes(Step::Release).is_empty(), "{actions:?}");
    assert!(writes(Step::Config).contains(".ea/config.toml"));
    // The repository holds its rule file already, so step 9 leaves it.
    assert!(!writes(Step::Config).contains(".ea/rules.yaml"));
    assert!(
        writes(Step::State)
            .iter()
            .any(|to| to.starts_with(".ea/local/runtime/log/")),
        "{actions:?}"
    );
    let seal = actions
        .iter()
        .find(|action| action.to == ".ea/state/MLS-0110.json")
        .ok_or("the seal's action")?;
    assert_eq!(seal.from, format!(".ea/generations/{F5_GENERATION}/"));
    assert!(seal.bytes > 0);
    Ok(())
}

#[test]
fn import_dry_run_and_shadow_receipt_count_the_committed_bytes() -> TestResult {
    let tree = Tree::unpack("F5")?;
    let receipt = imported(run(&tree.shadow_options())?)?;
    let ea = tree.hub.join("shadow").join("EAWF").join(".ea");
    let mut expected =
        fs::metadata(ea.join("config.toml"))?.len() + fs::metadata(ea.join("rules.yaml"))?.len();
    for path in files(&ea.join("state"))? {
        expected += fs::metadata(path)?.len();
    }
    assert_eq!(receipt.committed_bytes, expected);
    assert!(receipt.committed_bytes > 0);
    Ok(())
}

#[test]
fn import_shadow_receipt_names_each_shortened_decision_title() -> TestResult {
    let tree = Tree::unpack("F5")?;
    let ledger = tree
        .root
        .join(".ea")
        .join("generations")
        .join(F5_GENERATION)
        .join("ledger")
        .join("decision.jsonl");
    let text = fs::read_to_string(&ledger)?;
    let line = text
        .lines()
        .find(|line| line.contains("\"record_key\":\"D74\""))
        .ok_or("F5 holds D74")?;
    let mut row: serde_json::Value = serde_json::from_str(line)?;
    let title = "Keep the widget catalogue in one sorted file so every reader finds items fast";
    row["record_key"] = "D200".into();
    row["payload"]["payload"]["key"] = "D200".into();
    row["payload"]["payload"]["title"] = title.into();
    fs::write(&ledger, format!("{text}{}\n", serde_json::to_string(&row)?))?;
    tree.git_init("main", true)?;

    let receipt = imported(run(&tree.shadow_options())?)?;
    let shortened = Transform {
        key: "D200".to_owned(),
        field: "title".to_owned(),
        original_length: 77,
        reason: "title over the 72-character cap".to_owned(),
    };
    assert_eq!(receipt.transforms, vec![shortened]);
    let live = tree.hub.join("shadow").join("EAWF");
    assert_eq!(receipt_file(&live)?.imports, vec![receipt]);

    let plain = Tree::unpack("F5")?;
    plain.git_init("main", true)?;
    assert!(
        imported(run(&plain.shadow_options())?)?
            .transforms
            .is_empty()
    );
    Ok(())
}

#[test]
fn import_dry_run_keeps_a_valid_config_toml_and_reports_the_legacy_file() -> TestResult {
    let tree = Tree::unpack("F5")?;
    fs::write(
        tree.root.join(".ea").join("config.toml"),
        "schema_version = \"2.0\"\n\n[project]\ncode = \"EAWF\"\n",
    )?;
    tree.git_init("feature/import", false)?;
    let actions = planned(run(&Options {
        dry_run: true,
        ..tree.options()
    })?)?;
    let config: BTreeSet<String> = actions
        .iter()
        .filter(|action| action.step == Step::Config && action.action == ActionKind::Write)
        .map(|action| action.to.clone())
        .collect();
    assert!(
        config.contains(".ea/local/runtime/import/config-report.json"),
        "{actions:?}"
    );
    assert!(!config.contains(".ea/config.toml"), "{actions:?}");
    Ok(())
}

#[test]
fn import_shadow_receipt_counts_each_document_kind_it_converts() -> TestResult {
    let tree = Tree::unpack("F5")?;
    tree.git_init("main", true)?;
    let receipt = imported(run(&tree.shadow_options())?)?;
    for (kind, rows) in [("campaign", 2), ("sandbox_policy", 1)] {
        let count = receipt.counts.get(kind).ok_or(kind)?;
        assert_eq!(
            (count.source, count.written, count.destination),
            (rows, rows, Destination::State),
            "{kind}"
        );
    }
    assert!(!receipt.counts.contains_key("track_outcome"));
    Ok(())
}
