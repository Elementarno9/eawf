//! The git-side import steps over 0.7.4 fixture trees in git: the
//! converted tree that tracks no 0.7 path and merges its Decisions by
//! union, the lease worktrees that are moved with their work or removed
//! when they hold nothing, and the cutover merge that keeps the
//! repository's seals and configuration, also when it is rerun.
//!
//! Each test unpacks its archive into a temporary folder, makes it a git
//! repository with a root commit and edits only that copy. The 0.7 tier
//! name is read from the legacy module, so this file holds none of the
//! 0.7 words, and literals that would read as personal data are joined at
//! run time.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use eawf_layout::{Class, Env, GITATTRIBUTES_BLOCK, GITIGNORE_BLOCK, Instance, Repo};
use eawf_model::error::ExitCode;
use eawf_store::committed;
use eawf_store::import::config::{Action as ConfigAction, ReportRow};
use eawf_store::import::journal::{JournalRow, Status, Step};
use eawf_store::import::legacy::opt_in_path;
use eawf_store::import::receipt::{Mode, Receipt};
use eawf_store::import::run::{Action, ActionKind, LeaseFacts};
use eawf_store::import::{ImportError, Options, Outcome, run};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/legacy");

/// The variable that marks a child process and names its scratch folder.
const CHILD: &str = "EAWF_IMPORT_GIT_CHILD";

/// The variable git writes a trace of every command it runs to.
const GIT_TRACE: &str = "GIT_TRACE";

/// The generation id of F5.
const F5_GENERATION: &str = "gen-ca819f3245bf71a8";

/// F5's ACTIVE and SUPERSEDED Decisions by effective status.
const F5_RULED_DECISIONS: usize = 41;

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
        // Discovery resolves the folder through git, so the tests compare
        // with the same resolved path.
        let root = Repo::without_verbatim_prefix(fs::canonicalize(&root)?);
        Ok(Self {
            root,
            hub,
            instance: Instance::parse("default")?,
            _dir: dir,
        })
    }

    /// Unpacks F2 with both of its Milestones COMPLETED, so its conversion
    /// writes two seals.
    fn unpack_f2_completed() -> Result<Self, Box<dyn Error>> {
        let tree = Self::unpack("F2")?;
        let generation = tree.root.join(".ea").join("generations");
        let ledger = fs::read_dir(&generation)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<Result<Vec<_>, _>>()?
            .into_iter()
            .find(|path| path.is_dir())
            .ok_or("F2 holds its generation folder")?
            .join("ledger")
            .join("milestone.jsonl");
        let text = fs::read_to_string(&ledger)?;
        let completed = text.replace("\"CANCELLED\"", "\"COMPLETED\"");
        assert_ne!(completed, text, "F2's Milestones are CANCELLED");
        fs::write(&ledger, completed)?;
        Ok(tree)
    }

    /// Makes the tree a git repository on its own branch with every file
    /// in a root commit.
    fn git_init(&self) -> TestResult {
        git(&self.root, &["init", "-q", "-b", "feature/import"])?;
        git(&self.root, &["add", "-A"])?;
        git(&self.root, &["commit", "-q", "-m", "root"])?;
        Ok(())
    }

    fn options(&self) -> Options {
        Options {
            repo: self.root.clone(),
            from: None,
            shadow: false,
            dry_run: false,
            allow_old_clients: true,
            hub_home: self.hub.clone(),
            instance: self.instance.clone(),
        }
    }

    fn commit(&self, message: &str) -> TestResult {
        git(&self.root, &["commit", "-q", "-m", message])?;
        Ok(())
    }

    fn import_dir(&self) -> PathBuf {
        self.root
            .join(".ea")
            .join("local")
            .join("runtime")
            .join("import")
    }
}

/// Runs git in `dir` with no global or system configuration, a fixed
/// identity and no trace, so a trace holds only the importer's calls.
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
        .env_remove(GIT_TRACE)
        .output()?;
    if !output.status.success() {
        return Err(format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// The 0.7 tier name, as its opt-in declaration names it.
fn tier() -> Result<String, Box<dyn Error>> {
    let declaration = opt_in_path();
    let name = declaration
        .file_name()
        .ok_or("the declaration names a file")?
        .to_string_lossy();
    Ok(name.split('-').next().unwrap_or_default().to_owned())
}

/// The folder 0.7.4 makes lease worktrees in, relative to the root.
fn workspaces_rel() -> Result<String, Box<dyn Error>> {
    Ok(format!(".ea/local/{}/workspaces", tier()?))
}

/// Adds a lease worktree `name` on branch `lease/<name>` with one commit
/// adding `<name>.txt`, and returns its folder.
fn add_lease(tree: &Tree, name: &str) -> Result<PathBuf, Box<dyn Error>> {
    let folder = tree.root.join(workspaces_rel()?).join(name);
    let branch = format!("lease/{name}");
    git(
        &tree.root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            &branch,
            folder.to_str().ok_or("path")?,
        ],
    )?;
    fs::write(folder.join(format!("{name}.txt")), "work\n")?;
    git(&folder, &["add", "-A"])?;
    git(&folder, &["commit", "-q", "-m", &format!("{name} work")])?;
    Ok(folder)
}

/// A lease whose commit is on the main checkout's branch.
fn add_landed_lease(tree: &Tree, name: &str) -> Result<PathBuf, Box<dyn Error>> {
    let folder = add_lease(tree, name)?;
    git(
        &tree.root,
        &["merge", "-q", "--ff-only", &format!("lease/{name}")],
    )?;
    Ok(folder)
}

/// A lease with an unlanded commit, a changed tracked file and an
/// untracked one: two uncommitted entries.
fn add_quarantined_lease(tree: &Tree, name: &str) -> Result<PathBuf, Box<dyn Error>> {
    let folder = add_lease(tree, name)?;
    fs::write(folder.join(format!("{name}.txt")), "changed\n")?;
    fs::write(folder.join("scratch.txt"), "draft\n")?;
    Ok(folder)
}

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn file_sha256(path: &Path) -> Result<String, Box<dyn Error>> {
    Ok(sha256(&fs::read(path)?))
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

/// The seal files in `.ea/state/`, by file name.
fn seal_names(root: &Path) -> Result<BTreeSet<String>, Box<dyn Error>> {
    Ok(fs::read_dir(root.join(".ea").join("state"))?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<BTreeSet<String>, Box<dyn Error>>>()?
        .into_iter()
        .filter(|name| name.starts_with("MLS-") && name.ends_with(".json"))
        .collect())
}

fn decision_lines(root: &Path) -> Result<usize, Box<dyn Error>> {
    let path = root.join(".ea").join("state").join("decisions.jsonl");
    Ok(fs::read_to_string(path)?.lines().count())
}

fn journal_rows(tree: &Tree) -> Result<Vec<JournalRow>, Box<dyn Error>> {
    fs::read_to_string(tree.import_dir().join("journal.jsonl"))?
        .lines()
        .map(|line| Ok(serde_json::from_str(line)?))
        .collect()
}

/// The worktree folders git lists, with `/` separators.
fn worktree_paths(tree: &Tree) -> Result<Vec<String>, Box<dyn Error>> {
    Ok(git(&tree.root, &["worktree", "list", "--porcelain"])?
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(|path| path.replace('\\', "/"))
        .collect())
}

/// The child process's scratch folder, or `None` in the parent.
fn child_dir() -> Option<PathBuf> {
    std::env::var_os(CHILD).map(PathBuf::from)
}

/// Runs the test `name` again in a child process whose git calls write a
/// trace to `trace.log` in its scratch folder, and asserts that it passed.
fn in_traced_child(name: &str) -> TestResult {
    let dir = tempfile::tempdir()?;
    let output = Command::new(std::env::current_exe()?)
        .args([name, "--exact", "--nocapture", "--test-threads", "1"])
        .env(CHILD, dir.path())
        .env(GIT_TRACE, dir.path().join("trace.log"))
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

// Convert.

#[test]
fn import_git_convert_leaves_no_07_path_tracked_and_merges_decisions_by_union() -> TestResult {
    let tree = Tree::unpack("F5")?;
    tree.git_init()?;
    add_landed_lease(&tree, "wsh-landed")?;
    add_quarantined_lease(&tree, "wsh-held")?;

    let receipt = imported(run(&tree.options())?)?;
    assert_eq!(
        (receipt.import.as_str(), receipt.mode),
        (F5_GENERATION, Mode::Convert)
    );
    assert!(receipt.at.is_some());

    // Step 11 staged everything it lists, each with the sha256 of its
    // bytes, and nothing of the import is left unstaged.
    let cached: BTreeSet<String> = git(&tree.root, &["diff", "--cached", "--name-only"])?
        .lines()
        .map(str::to_owned)
        .collect();
    let listed: BTreeSet<String> = receipt.staged.iter().map(|row| row.path.clone()).collect();
    assert_eq!(listed, cached);
    for row in &receipt.staged {
        let path = tree.root.join(&row.path);
        match &row.sha256 {
            Some(digest) => assert_eq!(digest, &file_sha256(&path)?, "{}", row.path),
            None => assert!(!path.exists(), "{} is removed", row.path),
        }
    }
    assert!(listed.contains(".ea/config.toml"));
    assert!(listed.contains(".gitattributes"));
    let removal = receipt
        .staged
        .iter()
        .find(|row| row.path == ".ea/config.yaml")
        .ok_or("step 9 removes the 0.7 configuration")?;
    assert_eq!(removal.sha256, None);
    // A porcelain line `XY path` with a second column other than a space
    // is a change left out of the index.
    let status = git(
        &tree.root,
        &[
            "status",
            "--porcelain",
            "--",
            ".ea",
            ".gitignore",
            ".gitattributes",
        ],
    )?;
    assert!(
        status
            .lines()
            .all(|line| line.as_bytes().get(1) == Some(&b' ')),
        "every change of the import is staged:\n{status}"
    );

    // Spec 14 check 4, after the import commit.
    tree.commit("state: import the 0.7 tree")?;
    let tracked = git(&tree.root, &["ls-files", ".ea"])?;
    let word = tier()?
        .trim_end_matches(|c: char| c.is_ascii_digit())
        .to_owned();
    assert!(
        !tracked.to_lowercase().contains(&word),
        "no 0.7 path stays tracked:\n{tracked}"
    );
    assert!(!tracked.contains("settlements"), "{tracked}");
    assert!(
        tracked.lines().any(|line| line == ".ea/config.toml"),
        "{tracked}"
    );
    let local_tier = format!("local/{}", tier()?);
    let worktrees = worktree_paths(&tree)?;
    assert!(
        worktrees.iter().all(|path| !path.contains(&local_tier)),
        "{worktrees:?}"
    );
    // Spec 14 check 10.
    assert_eq!(
        git(
            &tree.root,
            &["check-attr", "merge", ".ea/state/decisions.jsonl"]
        )?,
        ".ea/state/decisions.jsonl: merge: union\n"
    );

    // The tree is managed, the managed blocks replaced the 0.7 one and
    // kept the lines outside it, and step 7 archived the ignored 0.7
    // files with a manifest.
    let found = Repo::discover(&tree.root, &Env::default())?;
    assert_eq!(found.class, Class::Managed);
    let ignore = fs::read_to_string(tree.root.join(".gitignore"))?;
    assert_eq!(ignore.matches(GITIGNORE_BLOCK).count(), 1, "{ignore}");
    assert!(ignore.contains("__pycache__/"));
    assert!(
        !ignore.contains(".ea/generations/journal.jsonl"),
        "{ignore}"
    );
    assert_eq!(
        fs::read_to_string(tree.root.join(".gitattributes"))?,
        GITATTRIBUTES_BLOCK
    );
    assert!(!tree.root.join(".ea").join("config.yaml").exists());
    let archive = tree.root.join(".ea").join("local").join("archive");
    let folder = fs::read_dir(&archive)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .find(|path| path.to_string_lossy().ends_with("-v07-layout"))
        .ok_or("step 7 writes its archive folder")?;
    let manifest = fs::read_to_string(folder.join("MANIFEST.tsv"))?;
    let lock = ".ea/store/release_record.jsonl.lock";
    assert!(
        manifest
            .lines()
            .any(|line| line.starts_with(&format!("{lock}\t"))),
        "{manifest}"
    );
    assert!(
        folder
            .join("store")
            .join("release_record.jsonl.lock")
            .is_file()
    );
    assert!(!tree.root.join(".ea").join("store").exists());

    // A second import without --from has nothing to do.
    assert_eq!(run(&tree.options())?, Outcome::AlreadyMigrated);
    Ok(())
}

#[test]
fn import_git_convert_stopped_after_step_8_resumes_and_finishes_steps_9_to_11() -> TestResult {
    // A clean run on another copy gives the staged list to match.
    let clean = Tree::unpack("F5")?;
    clean.git_init()?;
    let expected = imported(run(&clean.options())?)?.staged;

    // A folder where step 9 writes its report stops the convert there,
    // after step 8 left a managed tree.
    let tree = Tree::unpack("F5")?;
    tree.git_init()?;
    let blocker = tree.import_dir().join("config-report.json");
    fs::create_dir_all(&blocker)?;
    assert!(run(&tree.options()).is_err(), "step 9 stops on the folder");
    assert_eq!(
        Repo::discover(&tree.root, &Env::default())?.class,
        Class::Managed
    );
    fs::remove_dir_all(&blocker)?;
    // Step 9 reads the report before it writes, so it stopped with no
    // configuration file written.
    assert!(!tree.root.join(".ea").join("config.toml").exists());

    // The journal ends after step 8.
    let path = tree.import_dir().join("journal.jsonl");
    let rows = journal_rows(&tree)?;
    let cut = rows
        .iter()
        .position(|row| row.step == Step::Remove && row.status == Status::Done)
        .ok_or("the convert finished step 8")?
        + 1;
    let kept: String = fs::read_to_string(&path)?
        .lines()
        .take(cut)
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(&path, kept)?;

    let receipt = imported(run(&tree.options())?)?;
    assert_eq!(
        (receipt.import.as_str(), receipt.mode),
        (F5_GENERATION, Mode::Convert)
    );
    let added: Vec<(Step, Status)> = journal_rows(&tree)?
        .into_iter()
        .skip(cut)
        .map(|row| (row.step, row.status))
        .collect();
    assert_eq!(
        added,
        vec![
            (Step::Config, Status::Started),
            (Step::Config, Status::Done),
            (Step::Blocks, Status::Started),
            (Step::Blocks, Status::Done),
            (Step::Gate, Status::Started),
            (Step::Gate, Status::Done),
        ]
    );
    assert!(tree.root.join(".ea").join("config.toml").is_file());
    assert_eq!(receipt.staged, expected);
    // Finished, the tree is done.
    assert_eq!(run(&tree.options())?, Outcome::AlreadyMigrated);
    Ok(())
}

/// The sha256 of every file under `dir`, by path.
fn digests(dir: &Path) -> Result<BTreeMap<PathBuf, String>, Box<dyn Error>> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            found.extend(digests(&path)?);
        } else {
            let digest = file_sha256(&path)?;
            found.insert(path, digest);
        }
    }
    Ok(found)
}

#[test]
fn import_git_convert_outside_git_is_refused_and_writes_nothing() -> TestResult {
    let tree = Tree::unpack("F2")?;
    let before = digests(&tree.root)?;
    let error = match run(&tree.options()) {
        Err(error) => error,
        Ok(outcome) => return Err(format!("expected a refusal, got {outcome:?}").into()),
    };
    assert!(
        matches!(&error, ImportError::Usage(text)
            if text.starts_with("eawf import stages its result in git: ")
                && text.ends_with("is not in a git repository")),
        "{error}"
    );
    assert_eq!(error.exit(), ExitCode::UserError);
    assert_eq!(digests(&tree.root)?, before);
    assert!(digests(&tree.hub)?.is_empty(), "the hub home stays empty");
    Ok(())
}

// Lease worktrees.

#[test]
fn import_git_leases_prune_a_lease_whose_folder_is_gone_keeping_its_branch() -> TestResult {
    let tree = Tree::unpack("F2")?;
    tree.git_init()?;
    let gone = add_lease(&tree, "wsh-gone")?;
    fs::remove_dir_all(&gone)?;

    let actions = planned(run(&Options {
        dry_run: true,
        ..tree.options()
    })?)?;
    let leases: Vec<&Action> = actions
        .iter()
        .filter(|action| action.step == Step::Leases)
        .collect();
    assert_eq!(leases.len(), 1, "{actions:?}");
    assert_eq!(leases[0].from, format!("{}/wsh-gone", workspaces_rel()?));
    assert_eq!(leases[0].action, ActionKind::Prune);
    assert_eq!(leases[0].to, "");

    imported(run(&tree.options())?)?;
    let local_tier = format!("local/{}", tier()?);
    let worktrees = worktree_paths(&tree)?;
    assert!(
        worktrees.iter().all(|path| !path.contains(&local_tier)),
        "{worktrees:?}"
    );
    assert!(
        !git(&tree.root, &["branch", "--list", "lease/wsh-gone"])?.is_empty(),
        "the pruned lease keeps its branch"
    );
    Ok(())
}

#[test]
fn import_git_leases_move_a_quarantined_lease_with_its_work_and_remove_a_landed_one() -> TestResult
{
    let Some(dir) = child_dir() else {
        return in_traced_child(
            "import_git_leases_move_a_quarantined_lease_with_its_work_and_remove_a_landed_one",
        );
    };
    let tree = Tree::unpack("F2")?;
    tree.git_init()?;
    let landed = add_landed_lease(&tree, "wsh-landed")?;
    let held = add_quarantined_lease(&tree, "wsh-held")?;
    let workspaces = workspaces_rel()?;

    // Spec 14 check 19: the dry run lists the quarantined lease with its
    // path, branch and uncommitted count, and settles nothing.
    let actions = planned(run(&Options {
        dry_run: true,
        ..tree.options()
    })?)?;
    let leases: Vec<&Action> = actions
        .iter()
        .filter(|action| action.step == Step::Leases)
        .collect();
    assert_eq!(leases.len(), 2, "{actions:?}");
    let row = |name: &str| {
        leases
            .iter()
            .find(|action| action.from == format!("{workspaces}/{name}"))
            .copied()
            .ok_or(format!("the dry run lists {name}"))
    };
    let quarantined = row("wsh-held")?;
    assert_eq!(quarantined.action, ActionKind::Move);
    assert_eq!(quarantined.to, ".ea/worktrees/wsh-held");
    assert_eq!(
        quarantined.lease,
        Some(LeaseFacts {
            branch: Some("lease/wsh-held".to_owned()),
            uncommitted: 2,
        })
    );
    let clean = row("wsh-landed")?;
    assert_eq!(clean.action, ActionKind::Remove);
    assert_eq!(
        clean.lease,
        Some(LeaseFacts {
            branch: Some("lease/wsh-landed".to_owned()),
            uncommitted: 0,
        })
    );
    assert!(
        landed.is_dir() && held.is_dir(),
        "the dry run settles nothing"
    );

    imported(run(&tree.options())?)?;

    // The quarantined lease moved with its branch and its uncommitted
    // work.
    let moved = tree.root.join(".ea").join("worktrees").join("wsh-held");
    assert!(!held.exists());
    assert_eq!(
        git(&moved, &["branch", "--show-current"])?.trim(),
        "lease/wsh-held"
    );
    assert_eq!(fs::read_to_string(moved.join("wsh-held.txt"))?, "changed\n");
    assert_eq!(fs::read_to_string(moved.join("scratch.txt"))?, "draft\n");
    assert_eq!(git(&moved, &["status", "--porcelain"])?.lines().count(), 2);
    // The landed lease is gone with its branch.
    assert!(!landed.exists());
    assert_eq!(
        git(&tree.root, &["branch", "--list", "lease/wsh-landed"])?,
        ""
    );
    assert!(
        !git(&tree.root, &["branch", "--list", "lease/wsh-held"])?.is_empty(),
        "the quarantined lease keeps its branch"
    );
    let local_tier = format!("local/{}", tier()?);
    let worktrees = worktree_paths(&tree)?;
    assert!(
        worktrees.iter().all(|path| !path.contains(&local_tier)),
        "{worktrees:?}"
    );
    assert!(
        worktrees
            .iter()
            .any(|path| path.ends_with(".ea/worktrees/wsh-held")),
        "{worktrees:?}"
    );

    // No git call the importer made passed --force; the trace holds the
    // importer's calls only, as the test's own calls run untraced.
    let trace = fs::read_to_string(dir.join("trace.log"))?;
    let calls: Vec<&str> = trace
        .lines()
        .filter(|line| line.contains("trace: built-in: git"))
        .collect();
    assert!(
        calls.iter().any(|line| line.contains("worktree move")),
        "{trace}"
    );
    assert!(
        calls.iter().any(|line| line.contains("worktree remove")),
        "{trace}"
    );
    for line in &calls {
        let forced = line
            .split_whitespace()
            .any(|arg| matches!(arg, "--force" | "-f" | "-ff" | "-D" | "'--force'" | "'-f'"));
        assert!(!forced, "a forced git call: {line}");
    }
    Ok(())
}

#[test]
fn import_git_leases_source_passes_no_force_flag() -> TestResult {
    // The importer's git calls live in these modules; none names a force
    // flag, so no lease can be dropped against git's own refusal.
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("src")
        .join("import");
    for module in ["git.rs", "worktrees.rs", "run.rs"] {
        let text = fs::read_to_string(src.join(module))?;
        for flag in ["\"--force\"", "\"-f\"", "\"-D\""] {
            assert!(!text.contains(flag), "{module} passes {flag}");
        }
    }
    Ok(())
}

// Cutover merge.

/// A converted F2 repository with two seals, committed, and an F5 tree to
/// merge into it.
struct Cutover {
    repo: Tree,
    legacy: Tree,
}

impl Cutover {
    fn new() -> Result<Self, Box<dyn Error>> {
        let repo = Tree::unpack_f2_completed()?;
        repo.git_init()?;
        imported(run(&repo.options())?)?;
        repo.commit("state: import the fresh tree")?;
        assert_eq!(seal_names(&repo.root)?.len(), 2);
        let legacy = Tree::unpack("F5")?;
        Ok(Self { repo, legacy })
    }

    fn merge_options(&self) -> Options {
        Options {
            from: Some(self.legacy.root.clone()),
            ..self.repo.options()
        }
    }
}

#[test]
fn import_git_merge_keeps_existing_seals_and_config() -> TestResult {
    let cutover = Cutover::new()?;
    let root = &cutover.repo.root;
    let kept_seals: Vec<(PathBuf, String)> = seal_names(root)?
        .into_iter()
        .map(|name| {
            let path = root.join(".ea").join("state").join(name);
            file_sha256(&path).map(|digest| (path, digest))
        })
        .collect::<Result<_, _>>()?;
    let config = root.join(".ea").join("config.toml");
    let config_digest = file_sha256(&config)?;

    // Spec 14 check 14.
    let receipt = imported(run(&cutover.merge_options())?)?;
    assert_eq!(
        (receipt.import.as_str(), receipt.mode),
        (F5_GENERATION, Mode::Merge)
    );
    for (path, digest) in &kept_seals {
        assert_eq!(&file_sha256(path)?, digest, "{} is kept", path.display());
    }
    assert_eq!(seal_names(root)?.len(), 5);
    assert_eq!(decision_lines(root)?, F5_RULED_DECISIONS);
    assert_eq!(file_sha256(&config)?, config_digest);
    let report: Vec<ReportRow> = serde_json::from_str(&fs::read_to_string(
        cutover.repo.import_dir().join("config-report.json"),
    )?)?;
    assert!(
        report
            .iter()
            .any(|row| row.action == ConfigAction::Reported && row.target.is_some()),
        "{report:?}"
    );
    assert!(
        report.iter().all(|row| row.action != ConfigAction::Applied),
        "a merge applies no leaf: {report:?}"
    );

    // The merge staged the new seals and Decisions, and ran none of
    // steps 6, 7 and 10.
    for key in ["MLS-0100", "MLS-0105", "MLS-0110"] {
        let path = format!(".ea/state/{key}.json");
        assert!(
            receipt
                .staged
                .iter()
                .any(|row| row.path == path && row.sha256.is_some()),
            "{path} is staged"
        );
    }
    let steps: BTreeSet<Step> = journal_rows(&cutover.repo)?
        .into_iter()
        .filter(|row| row.import == F5_GENERATION)
        .map(|row| row.step)
        .collect();
    assert!(steps.contains(&Step::Gate));
    for skipped in [Step::Leases, Step::Tidy, Step::Blocks] {
        assert!(!steps.contains(&skipped), "a merge runs no step {skipped}");
    }

    // Spec 14 check 3: without --from the managed tree is done.
    cutover.repo.commit("state: import the 0.7 tree")?;
    assert_eq!(run(&cutover.repo.options())?, Outcome::AlreadyMigrated);
    Ok(())
}

#[test]
fn import_git_merge_rerun_after_step_3_continues_over_its_own_records() -> TestResult {
    let cutover = Cutover::new()?;
    let root = &cutover.repo.root;
    imported(run(&cutover.merge_options())?)?;
    cutover.repo.commit("state: import the 0.7 tree")?;
    let repo = Repo {
        main_root: root.clone(),
        class: Class::Managed,
    };
    let records = committed::read(&repo)?.state.len();
    let seals: Vec<String> = seal_names(root)?
        .into_iter()
        .map(|name| file_sha256(&root.join(".ea").join("state").join(name)))
        .collect::<Result<_, _>>()?;

    // The merge stopped after step 3: its step 4 row and every later one
    // are gone, while its records stay in the repository.
    let path = cutover.repo.import_dir().join("journal.jsonl");
    let rows = journal_rows(&cutover.repo)?;
    let cut = rows
        .iter()
        .position(|row| {
            row.import == F5_GENERATION && row.step == Step::State && row.status == Status::Done
        })
        .ok_or("the merge finished step 3")?
        + 1;
    let kept: String = fs::read_to_string(&path)?
        .lines()
        .take(cut)
        .map(|line| format!("{line}\n"))
        .collect();
    fs::write(&path, kept)?;

    let rerun = imported(run(&cutover.merge_options())?)?;
    assert_eq!(rerun.mode, Mode::Merge);
    let added: Vec<(Step, Status)> = journal_rows(&cutover.repo)?
        .into_iter()
        .skip(cut)
        .map(|row| (row.step, row.status))
        .take(2)
        .collect();
    assert_eq!(
        added,
        vec![(Step::Seals, Status::Started), (Step::Seals, Status::Done)]
    );
    assert_eq!(committed::read(&repo)?.state.len(), records);
    let after: Vec<String> = seal_names(root)?
        .into_iter()
        .map(|name| file_sha256(&root.join(".ea").join("state").join(name)))
        .collect::<Result<_, _>>()?;
    assert_eq!(after, seals);
    assert_eq!(decision_lines(root)?, F5_RULED_DECISIONS);
    Ok(())
}
