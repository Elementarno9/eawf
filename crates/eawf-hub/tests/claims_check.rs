//! What the hub checks before and while it commits the work of a Run: the
//! changed paths against the report and the write claims, whatever the worker
//! wrote into its index, and the head of the Task branch, so a repeat of the
//! step after a stop of the hub makes no second commit.
//!
//! A commit needs the jail of the pre-commit hook, so each test that makes one
//! runs on Linux only.

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use eawf_git::worktree::TaskWorktree;
use eawf_hub::jail::commit::{CommitError, GateJail, HOOK_LIMIT, Reported, commit_reported};
use eawf_hub::journal;
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{RepoState, Repos, Settings};
use eawf_hub::resolve::repo_for;
use eawf_hub::server::{Hub, HubParts};
use eawf_hub::transport::PeerIdentity;
use eawf_hub::worker::packet::{Change, left_files};
use eawf_layout::{Class, GITIGNORE_BLOCK, Instance, Repo, RuntimeKind};
use eawf_store::log::NewRecord;
use eawf_store::record::{
    BatchStepDone, Body, CommittedRef, DispatchedRef, ObjectId, PlanApplied, ReportedRef, Verdict,
    WriterInfo,
};
use eawf_store::registry::{Registry, RepoEntry, repo_id};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const TASK: &str = "ABC-0001";

const BATCH: &str = "BAT-0001";

const RUN: &str = "RUN-00000001";

/// The one write claim of the Task.
const CLAIM: &str = "src/a";

/// Set in the process of a test that [`under_a_global_ignore_file`] started.
const IGNORES: &str = "EAWF_TEST_GLOBAL_IGNORES";

/// The longest a test waits for the store lock of a stopped hub.
const PATIENCE: Duration = Duration::from_secs(20);

/// `git <args>` in `dir`, its standard output.
fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = eawf_layout::process::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        let printed = String::from_utf8_lossy(&output.stderr);
        return Err(format!("git {} failed: {printed}", args.join(" ")).into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

/// A git repository whose plan holds ABC-0001 with the claim [`CLAIM`], and
/// that Task's worktree with the files `src/a/kept`, `src/a/gone`, `src/ab`
/// and `docs/page`.
struct Fixture {
    _root: TempDir,
    base: PathBuf,
    repo: Repo,
    tree: TaskWorktree,
    state: Arc<RepoState>,
}

impl Fixture {
    async fn new() -> Result<Self, Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        // git cannot add a linked worktree under a Windows `\\?\` path.
        let base = Repo::without_verbatim_prefix(fs::canonicalize(root.path())?);
        let main = base.join("main");
        fs::create_dir_all(&main)?;
        git(&main, &["init", "--quiet", "--initial-branch=feature/abc"])?;
        // What the host configures must not reach the fixture.
        let hooks = main.join(".git").join("hooks");
        for (name, value) in [
            ("user.name", "eawf fixture"),
            ("user.email", ""),
            ("core.autocrlf", "false"),
            ("core.hooksPath", &hooks.to_string_lossy()),
        ] {
            git(&main, &["config", name, value])?;
        }
        let repo = Repo {
            main_root: main.clone(),
            class: Class::Managed,
        };
        let decisions = repo.decisions();
        fs::create_dir_all(decisions.parent().ok_or("no parent")?)?;
        fs::write(decisions, "")?;
        fs::write(
            repo.config(),
            "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
        )?;
        fs::write(main.join(".gitignore"), GITIGNORE_BLOCK)?;
        for file in ["src/a/kept", "src/a/gone", "src/ab", "docs/page"] {
            let path = main.join(file);
            fs::create_dir_all(path.parent().ok_or("no parent")?)?;
            fs::write(path, format!("the text of {file}\n"))?;
        }
        git(&main, &["add", "--all"])?;
        git(&main, &["commit", "--quiet", "-m", "managed tree"])?;
        let common_dir = main.join(".git");
        let entry = RepoEntry {
            code: "ABC".parse()?,
            repo_id: repo_id(&common_dir)?,
            main_root: main.clone(),
            common_dir: Some(common_dir),
            workspace: None,
            registered_at: "2026-01-01T00:00:00Z".parse()?,
        };
        let home = base.join("hub");
        fs::create_dir_all(&home)?;
        Registry {
            repos: [("ABC".to_owned(), entry)].into_iter().collect(),
            ..Registry::default()
        }
        .write(&home.join(REGISTRY_FILE))?;
        let state = open(&home, &main).await?;
        let tree = eawf_git::worktree::ensure(&main, &repo.worktree("abc-0001"), &TASK.parse()?)?;
        let fixture = Self {
            _root: root,
            base,
            repo,
            tree,
            state,
        };
        fixture.plan().await?;
        fixture.dispatched(RUN).await?;
        Ok(fixture)
    }

    async fn plan(&self) -> TestResult {
        let applied: PlanApplied = serde_json::from_value(json!({
            "plan": "PRV-0001",
            "milestone": {
                "key": "MLS-0001", "track": "TRK-CORE", "title": "m", "description": "",
                "status": "ACTIVE", "branch": "feature/abc", "base": self.head()?.as_str(),
            },
            "batches": [{
                "key": BATCH, "milestone": "MLS-0001", "status": "ACTIVE", "title": "b",
            }],
            "tasks": [{
                "key": TASK, "title": "t", "kind": "feature", "origin": null, "intent": "i",
                "criteria": [{"id": "c1", "text": "it works"}], "write_claims": [CLAIM],
                "batch": BATCH, "gates": [], "status": "RUNNING",
            }],
            "cancelled": [],
        }))?;
        self.state
            .submit(NewRecord {
                actor: "hub".to_owned(),
                body: Body::PlanApplied(Box::new(applied)),
            })?
            .await?;
        Ok(())
    }

    /// Journals that the worker of `run` started at the present head and
    /// reported.
    async fn dispatched(&self, run: &str) -> TestResult {
        for step in [
            BatchStepDone::Dispatched(DispatchedRef {
                provider_session: "session".to_owned(),
                head: Some(self.head()?),
                had_changes: false,
            }),
            BatchStepDone::Reported(ReportedRef {
                verdict: Verdict::Pass,
            }),
        ] {
            let (task, run) = (Some(TASK.parse()?), Some(run.parse()?));
            journal::append(&self.state, BATCH.parse()?, task, run, step).await?;
        }
        Ok(())
    }

    fn path(&self, file: &str) -> PathBuf {
        self.tree.path.join(file)
    }

    fn write(&self, file: &str, text: &str) -> TestResult {
        let path = self.path(file);
        fs::create_dir_all(path.parent().ok_or("no parent")?)?;
        Ok(fs::write(path, text)?)
    }

    fn git(&self, args: &[&str]) -> Result<String, Box<dyn Error>> {
        git(&self.tree.path, args)
    }

    fn head(&self) -> Result<ObjectId, Box<dyn Error>> {
        let branch = format!("refs/heads/{}", self.tree.branch);
        let head = git(&self.repo.main_root, &["rev-parse", &branch])?;
        Ok(ObjectId::try_from(head.trim().to_owned())?)
    }

    /// The head, the entries of the index and the text of every file.
    fn stands(&self) -> Result<impl PartialEq + std::fmt::Debug + use<>, Box<dyn Error>> {
        let mut files = BTreeMap::new();
        let mut folders = vec![self.tree.path.clone()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder)? {
                let path = entry?.path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    files.insert(path.clone(), fs::read(path)?);
                }
            }
        }
        Ok((self.head()?, self.git(&["ls-files", "--stage"])?, files))
    }

    /// Turns sparse checkouts on in the configuration all worktrees share, and
    /// gives the Task's worktree the patterns `patterns`, as its worker can.
    fn sparse(&self, patterns: &str) -> TestResult {
        git(
            &self.repo.main_root,
            &["config", "core.sparseCheckout", "true"],
        )?;
        let info = self.tree.git_dir.join("info");
        fs::create_dir_all(&info)?;
        Ok(fs::write(info.join("sparse-checkout"), patterns)?)
    }

    /// Commits the work of `run`, whose report lists `listed`.
    async fn commit_of(
        &self,
        run: &str,
        listed: &[&str],
    ) -> Result<Result<CommittedRef, CommitError>, Box<dyn Error>> {
        let reported = Reported {
            batch: BATCH.parse()?,
            task: TASK.parse()?,
            run: run.parse()?,
            main: self.repo.main_root.clone(),
            tree: self.tree.clone(),
            paths: listed
                .iter()
                .map(|path| path.parse())
                .collect::<Result<_, _>>()?,
            claims: vec![CLAIM.parse()?],
            message: "feat: do the work\n\nThe work.".to_owned(),
            merged: None,
            worked_since: None,
        };
        let cancelled = std::future::pending();
        Ok(commit_reported(&self.state, reported, self.gate()?, cancelled, || Ok(())).await)
    }

    async fn commit(
        &self,
        listed: &[&str],
    ) -> Result<Result<CommittedRef, CommitError>, Box<dyn Error>> {
        self.commit_of(RUN, listed).await
    }

    #[cfg(not(target_os = "linux"))]
    fn gate(&self) -> Result<GateJail, Box<dyn Error>> {
        assert!(self.base.is_dir());
        Ok(GateJail { limit: HOOK_LIMIT })
    }

    /// The gate jail over the Task worktree, with the jail off.
    #[cfg(target_os = "linux")]
    fn gate(&self) -> Result<GateJail, Box<dyn Error>> {
        use eawf_jail::credential::Credential;
        use eawf_jail::{Confinement, Limits, RunJail, Workspace};

        let folder = |name: &str| {
            let folder = self.base.join("run").join(name);
            fs::create_dir_all(&folder).map(|()| folder)
        };
        Ok(GateJail {
            jail: RunJail {
                run: RUN.parse()?,
                operator_home: folder("operator")?,
                run_home: folder("home")?,
                run_tmp: folder("tmp")?,
                proxy_socket: self.base.join("run").join("proxy.sock"),
                relay: None,
                main_checkout: self.repo.main_root.clone(),
                workspace: Workspace::Worktree {
                    path: self.tree.path.clone(),
                    git_admin: self.tree.git_dir.clone(),
                },
                toolchain_dirs: Vec::new(),
                toolchain_cache: folder("cache")?,
                credential: Credential::None,
                limits: Limits {
                    memory_max_bytes: 1 << 30,
                    tasks_max: 256,
                },
                scope: "eawf-test-claims".to_owned(),
            },
            hub: std::iter::empty().collect(),
            confinement: Confinement::Off,
            limit: HOOK_LIMIT,
        })
    }

    /// The lines of the run stream, oldest first.
    fn lines(&self) -> Result<(PathBuf, Vec<String>), Box<dyn Error>> {
        let folder = self.repo.runtime_path(RuntimeKind::Log);
        let file = fs::read_dir(folder)?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("run-"))
            })
            .ok_or("no run stream")?;
        let text = fs::read_to_string(&file)?;
        Ok((file, text.lines().map(str::to_owned).collect()))
    }

    /// The data of each record of `kind` in the run stream.
    fn records(&self, kind: &str) -> Result<Vec<Value>, Box<dyn Error>> {
        let mut found = Vec::new();
        for line in self.lines()?.1 {
            let mut record: Value = serde_json::from_str(&line)?;
            if record["kind"] == kind {
                found.push(record["data"].take());
            }
        }
        Ok(found)
    }

    /// The `committed` steps.
    fn committed(&self) -> Result<Vec<Value>, Box<dyn Error>> {
        let mut steps = self.records("batch.step")?;
        steps.retain(|step| step["step"] == "committed");
        Ok(steps)
    }

    /// Asserts that a report of `listed` is refused with exactly `message`,
    /// whose code comes first in it, and that nothing moved.
    async fn refuses(&self, listed: &[&str], message: &str) -> TestResult {
        let before = self.stands()?;
        let Err(error) = self.commit(listed).await? else {
            return Err(format!("committed, not refused: {message}").into());
        };
        assert_eq!(error.to_string(), message);
        assert_eq!(message.split(':').next(), Some(error.code()));
        assert_eq!(self.stands()?, before, "{message}");
        assert!(self.committed()?.is_empty() && self.records("commit.intent")?.is_empty());
        Ok(())
    }
}

/// Runs the test `name` again in a process whose git has a global ignore file
/// that hides each file named `hidden`, as an operator's own configuration
/// may. Returns whether this is that process already, which is to do the test.
fn under_a_global_ignore_file(name: &str) -> Result<bool, Box<dyn Error>> {
    if std::env::var_os(IGNORES).is_some() {
        return Ok(true);
    }
    let folder = tempfile::tempdir()?;
    let rules = folder.path().join("ignore");
    fs::write(&rules, "hidden\n")?;
    let global = folder.path().join("gitconfig");
    fs::write(&global, "")?;
    let file = global.to_string_lossy();
    let rules = rules.to_string_lossy();
    git(
        folder.path(),
        &["config", "--file", &file, "core.excludesFile", &rules],
    )?;
    let output = eawf_layout::process::command(std::env::current_exe()?)
        .args([name, "--exact", "--nocapture"])
        .env("GIT_CONFIG_GLOBAL", &global)
        .env(IGNORES, "1")
        .stdin(Stdio::null())
        .output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && text.contains("1 passed"),
        "{text}{}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(false)
}

/// Opens the repository `main` in a new hub with the home `home`, waiting
/// while a stopped hub still holds its store.
async fn open(home: &Path, main: &Path) -> Result<Arc<RepoState>, Box<dyn Error>> {
    let instance = Instance::parse("test")?;
    let settings = Settings::new(WriterInfo {
        version: env!("CARGO_PKG_VERSION").parse()?,
        instance: instance.clone(),
    });
    let hub = Arc::new(Hub::new(HubParts::new(
        PeerIdentity::Uid(0),
        Repos::new(settings),
        RegistryTask::load(Identity::running(instance, home.to_path_buf())),
    )));
    let deadline = Instant::now() + PATIENCE;
    loop {
        match repo_for(&hub, main).await {
            Ok(state) => return Ok(state),
            Err(refusal) if Instant::now() > deadline => return Err(format!("{refusal:?}").into()),
            Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_check_stops_a_report_that_differs_from_the_changes() -> TestResult {
    let mismatch = |sides: &str| format!("changed_paths_mismatch: {TASK} {sides}");
    let hint = "(leave an unchanged path out of the report)";

    let fixture = Fixture::new().await?;
    fixture
        .refuses(
            &["src/a/kept"],
            &mismatch(&format!("unchanged: src/a/kept {hint}")),
        )
        .await?;
    fixture.write("src/a/new", "new\n")?;
    fixture
        .refuses(&[], &mismatch("unlisted: src/a/new"))
        .await?;
    fixture.write("src/a/kept", "changed\n")?;
    fixture
        .refuses(&["src/a/new"], &mismatch("unlisted: src/a/kept"))
        .await?;
    fs::remove_file(fixture.path("src/a/gone"))?;
    fixture
        .refuses(
            &["src/a/new", "src/a/kept", "src/a/absent", "docs/page"],
            &mismatch(&format!(
                "unlisted: src/a/gone; unchanged: docs/page, src/a/absent {hint}"
            )),
        )
        .await?;
    // A listed folder is not the files in it.
    fixture
        .refuses(
            &["src/a"],
            &mismatch(&format!(
                "unlisted: src/a/gone, src/a/kept, src/a/new; unchanged: src/a {hint}"
            )),
        )
        .await
}

/// The two commands the first message of a Run names for its report.
const OF_THE_WORKER: [&str; 2] = [
    "git -c core.quotePath=false diff --name-only --no-renames HEAD",
    "git -c core.quotePath=false ls-files --others --exclude-standard",
];

impl Fixture {
    /// What the commands [`OF_THE_WORKER`] print, each line once.
    fn worker_lists(&self) -> Result<BTreeSet<String>, Box<dyn Error>> {
        let mut found = BTreeSet::new();
        for command in OF_THE_WORKER {
            let args: Vec<&str> = command.split(' ').skip(1).collect();
            found.extend(self.git(&args)?.lines().map(str::to_owned));
        }
        Ok(found)
    }

    /// Makes the repository `src/a/nested` with one commit.
    fn nested(&self) -> TestResult {
        self.write("src/a/nested/file", "one\n")?;
        let nested = self.path("src/a/nested");
        git(&nested, &["init", "--quiet"])?;
        git(&nested, &["config", "user.name", "eawf fixture"])?;
        git(&nested, &["config", "user.email", ""])?;
        // Else git works on in the folder after the commit returned.
        git(&nested, &["config", "maintenance.auto", "false"])?;
        git(&nested, &["add", "file"])?;
        git(&nested, &["commit", "--quiet", "-m", "one"])?;
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_check_lists_what_the_commands_of_the_worker_print() -> TestResult {
    let packet = include_str!("../src/worker/packet.rs");
    for command in OF_THE_WORKER {
        assert!(packet.contains(&format!("`{command}`")), "{command}");
    }
    let fixture = Fixture::new().await?;
    fixture.write("src/a/kept", "staged\n")?;
    fixture.git(&["add", "src/a/kept"])?;
    fixture.write("docs/page", "changed\n")?;
    fs::rename(fixture.path("src/a/gone"), fixture.path("src/a/moved"))?;
    fs::remove_file(fixture.path("src/ab"))?;
    fixture.write("src/a/meant", "new\n")?;
    fixture.git(&["add", "--intent-to-add", "src/a/meant"])?;
    let name = "src/a/folder/caf\u{e9} \u{43c}\u{438}\u{440}";
    fixture.write(name, "new\n")?;
    fixture.nested()?;
    let printed = fixture.worker_lists()?;

    let listed = eawf_git::commit::changed_paths(&fixture.tree.path)?;

    let listed: BTreeSet<String> = listed
        .into_iter()
        .map(String::from_utf8)
        .collect::<Result<_, _>>()?;
    assert_eq!(listed, printed);
    let expected = [
        "docs/page",
        name,
        "src/a/gone",
        "src/a/kept",
        "src/a/meant",
        "src/a/moved",
        "src/a/nested/",
        "src/ab",
    ];
    assert_eq!(listed, expected.map(str::to_owned).into());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_check_leaves_a_listed_repository_to_the_refusal_that_names_it() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.nested()?;
    let before = fixture.stands()?;
    // As git prints it, and as a folder is often written.
    for listed in ["src/a/nested/", "src/a/nested"] {
        let refused = fixture.commit(&[listed]).await?;
        assert_eq!(
            refused.map_err(|error| error.to_string()),
            Err(
                "src/a/nested is a git repository of its own, which the hub does not add"
                    .to_owned()
            ),
            "{listed}"
        );
        assert_eq!(fixture.stands()?, before);
    }
    fixture
        .refuses(
            &[],
            &format!("changed_paths_mismatch: {TASK} unlisted: src/a/nested/"),
        )
        .await
}

/// The command of the worker names a file taken out of the index alone, and
/// the file is what HEAD has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_check_tells_the_worker_to_leave_out_a_file_only_its_index_lost() -> TestResult {
    let fixture = Fixture::new().await?;
    fixture.git(&["rm", "--quiet", "--cached", "src/a/kept"])?;
    assert_eq!(
        fixture.worker_lists()?,
        ["src/a/kept".to_owned()].into(),
        "what the worker copies"
    );

    let refused = fixture.commit(&["src/a/kept"]).await?;

    assert_eq!(
        refused.map_err(|error| error.to_string()),
        Err(format!(
            "changed_paths_mismatch: {TASK} unchanged: src/a/kept (leave an unchanged path out of the report)"
        ))
    );
    fixture.commit(&[]).await??;
    assert!(fixture.records("commit.intent")?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_check_stops_a_change_outside_the_claims() -> TestResult {
    let outside = |paths: &str| {
        format!("write_claim_violation: {TASK} changed paths outside its write claims: {paths}")
    };

    let fixture = Fixture::new().await?;
    fixture.write("src/ab", "changed\n")?;
    fixture.refuses(&["src/ab"], &outside("src/ab")).await?;
    fixture.write("docs/new", "new\n")?;
    fixture.write("src/a/new", "new\n")?;
    // The claims go first where the report differs too.
    fixture.refuses(&[], &outside("docs/new, src/ab")).await?;

    // An ignore file is a file like any other.
    let fixture = Fixture::new().await?;
    fixture.write("docs/.gitignore", "new\n")?;
    let tracked = fs::read_to_string(fixture.path(".gitignore"))?;
    fixture.write(".gitignore", &format!("{tracked}new\n"))?;
    fixture
        .refuses(
            &[".gitignore", "docs/.gitignore"],
            &outside(".gitignore, docs/.gitignore"),
        )
        .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_check_of_no_change_makes_no_commit_and_records_the_head() -> TestResult {
    let fixture = Fixture::new().await?;
    let before = fixture.stands()?;
    let head = fixture.head()?;

    let committed = fixture.commit(&[]).await??;

    assert_eq!(committed.sha, head);
    assert_eq!(
        committed.tree.as_str(),
        fixture.git(&["rev-parse", "HEAD^{tree}"])?.trim()
    );
    assert_eq!(fixture.stands()?, before);
    let steps = fixture.committed()?;
    assert_eq!(steps.len(), 1, "{steps:?}");
    assert_eq!(steps[0]["ref"]["sha"], head.as_str());
    assert!(fixture.records("commit.intent")?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_forged_marks_and_exclude_rules_of_the_worker_hide_no_change() -> TestResult {
    for mark in ["--skip-worktree", "--assume-unchanged"] {
        let fixture = Fixture::new().await?;
        // Nor does it matter that the repository uses sparse checkouts, where
        // the patterns of a worktree can hide a deleted file.
        fixture.sparse("/docs/\n")?;
        fixture.git(&["update-index", mark, "src/a/kept", "src/a/gone"])?;
        fixture.write("src/a/kept", "changed\n")?;
        fs::remove_file(fixture.path("src/a/gone"))?;

        let refused = fixture.commit(&[]).await?;

        assert_eq!(
            refused.map_err(|error| error.to_string()),
            Err(format!(
                "changed_paths_mismatch: {TASK} unlisted: src/a/gone, src/a/kept"
            )),
            "{mark}"
        );
    }

    let fixture = Fixture::new().await?;
    fixture.sparse("/docs/\n")?;
    fs::write(fixture.tree.git_dir.join("info/exclude"), "*\n")?;
    fixture.write("src/a/new", "new\n")?;
    fixture
        .refuses(
            &[],
            &format!("changed_paths_mismatch: {TASK} unlisted: src/a/new"),
        )
        .await?;
    // Nor does a file the worker put into the index only.
    fixture.git(&["add", "--sparse", "src/a/new"])?;
    fs::remove_file(fixture.path("src/a/new"))?;
    fixture.commit(&[]).await??;
    assert!(!fixture.git(&["ls-files"])?.contains("src/a/new"));
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_forged_nothing_by_a_worktree_made_in_a_sparse_repository() -> TestResult {
    let fixture = Fixture::new().await?;
    let main = &fixture.repo.main_root;
    git(main, &["config", "core.sparseCheckout", "true"])?;
    fs::create_dir_all(main.join(".git/info"))?;
    fs::write(main.join(".git/info/sparse-checkout"), "/docs/\n")?;
    git(main, &["read-tree", "-m", "-u", "HEAD"])?;
    assert!(!main.join("src/a/kept").exists(), "the main one is sparse");

    let path = fixture.repo.worktree("abc-0002");
    let tree = eawf_git::worktree::ensure(main, &path, &"ABC-0002".parse()?)?;

    for file in ["src/a/kept", "src/a/gone", "src/ab", "docs/page"] {
        assert!(tree.path.join(file).is_file(), "{file}");
    }
    assert!(eawf_git::commit::changed_paths(&tree.path)?.is_empty());
    assert!(!main.join("src/a/kept").exists(), "it stays sparse");
    assert_eq!(git(main, &["status", "--porcelain"])?, "");
    Ok(())
}

/// `git sparse-checkout set` keeps its settings in a file that git copies into
/// each new worktree.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_forged_nothing_by_a_worktree_made_beside_a_sparse_checkout() -> TestResult {
    for how in [&["--cone", "docs"][..], &["--no-cone", "/docs/"]] {
        let fixture = Fixture::new().await?;
        let main = &fixture.repo.main_root;
        git(main, &[&["sparse-checkout", "set"], how].concat())?;
        let own = main.join(".git/config.worktree");
        let settings = fs::read_to_string(&own)?;
        assert!(settings.contains("sparseCheckout"), "{settings}");
        let index = git(main, &["ls-files", "-t", "--stage"])?;
        let (path, task) = (fixture.repo.worktree("abc-0002"), "ABC-0002".parse()?);

        for _ in 0..2 {
            let tree = eawf_git::worktree::ensure(main, &path, &task)?;
            for file in ["src/a/kept", "src/a/gone", "src/ab", "docs/page"] {
                assert!(tree.path.join(file).is_file(), "{how:?}: {file}");
            }
            assert_eq!(fs::read(tree.git_dir.join("config.worktree"))?, b"");
            assert!(eawf_git::commit::changed_paths(&tree.path)?.is_empty());
        }

        assert_eq!(fs::read_to_string(&own)?, settings, "{how:?}");
        assert_eq!(git(main, &["ls-files", "-t", "--stage"])?, index, "{how:?}");
        assert!(!main.join("src/a/kept").exists(), "{how:?}");
        assert_eq!(git(main, &["status", "--porcelain"])?, "", "{how:?}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_check_sees_a_file_only_the_global_ignore_file_hides() -> TestResult {
    let name = "claims_check_sees_a_file_only_the_global_ignore_file_hides";
    if !under_a_global_ignore_file(name)? {
        return Ok(());
    }
    let fixture = Fixture::new().await?;
    fixture.write("src/a/hidden", "new\n")?;
    fixture
        .refuses(
            &[],
            &format!("changed_paths_mismatch: {TASK} unlisted: src/a/hidden"),
        )
        .await?;
    // The ignore file of the repository still counts.
    fixture.write("src/a/.gitignore", "/hidden\n/.gitignore\n")?;
    fixture.commit(&[]).await??;
    assert!(fixture.records("commit.intent")?.is_empty());
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claims_forged_marks_hide_no_file_from_the_next_packet() -> TestResult {
    for mark in ["--skip-worktree", "--assume-unchanged"] {
        let fixture = Fixture::new().await?;
        fixture.git(&["update-index", mark, "src/a/kept", "src/a/gone"])?;
        fixture.write("src/a/kept", "changed\n")?;
        fs::remove_file(fixture.path("src/a/gone"))?;
        fixture.write("src/a/new", "new\n")?;
        fixture.git(&["add", "src/a/new"])?;
        // Out of the index alone, so it is what the last commit has.
        fixture.git(&["rm", "--quiet", "--cached", "docs/page"])?;
        // A killed git of the worker leaves its locks.
        for lock in ["index.lock", "HEAD.lock"] {
            fs::write(fixture.tree.git_dir.join(lock), "")?;
        }

        let left = left_files(&fixture.tree, true)?;

        let left: Vec<_> = left
            .iter()
            .map(|file| (file.path.as_str(), file.change))
            .collect();
        assert_eq!(
            left,
            [
                ("src/a/gone", Change::Deleted),
                ("src/a/kept", Change::Changed),
                ("src/a/new", Change::New),
            ],
            "{mark}"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commit_repeat_refuses_a_commit_of_the_worker() -> TestResult {
    let fixture = Fixture::new().await?;
    let base = fixture.head()?;
    fixture.write("src/a/new", "new\n")?;
    fixture.git(&["add", "src/a/new"])?;
    fixture.git(&["commit", "--quiet", "-m", "by the worker"])?;
    fixture.write("src/a/kept", "changed\n")?;
    let head = fixture.head()?;

    fixture
        .refuses(
            &["src/a/kept", "src/a/new"],
            &format!(
                "head_moved: {TASK} HEAD {} is neither the recorded base {} nor a commit the hub made on it",
                head.as_str(),
                base.as_str()
            ),
        )
        .await
}

/// The tests that make commits, for which a pre-commit hook may run.
#[cfg(target_os = "linux")]
mod commits {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    impl Fixture {
        /// Installs `script` as the repository's pre-commit hook.
        fn hook(&self, script: &str) -> TestResult {
            let hook = self.repo.main_root.join(".git/hooks/pre-commit");
            fs::create_dir_all(hook.parent().ok_or("no parent")?)?;
            fs::write(&hook, format!("#!/bin/sh\n{script}\n"))?;
            Ok(fs::set_permissions(
                &hook,
                fs::Permissions::from_mode(0o755),
            )?)
        }

        /// How many commits the Task branch has on `base`.
        fn commits_on(&self, base: &ObjectId) -> Result<String, Box<dyn Error>> {
            let range = format!("{}..HEAD", base.as_str());
            Ok(self
                .git(&["rev-list", "--count", &range])?
                .trim()
                .to_owned())
        }

        /// Stops the hub, takes back every record after the last one of
        /// `kind`, as a hub that stopped right after it leaves the log, and
        /// opens the repository in a new hub.
        async fn stopped_after(self, kind: &str) -> Result<Self, Box<dyn Error>> {
            let (file, mut lines) = self.lines()?;
            let named = format!("\"kind\":\"{kind}\"");
            let last = lines
                .iter()
                .rposition(|line| line.contains(&named))
                .ok_or("no such record")?;
            lines.truncate(last + 1);
            let Self {
                _root,
                base,
                repo,
                tree,
                state,
            } = self;
            drop(state);
            // The writer ends with its last holder; until then a new hub
            // is refused the store.
            let state = open(&base.join("hub"), &repo.main_root).await?;
            drop(state);
            fs::write(file, lines.join("\n") + "\n")?;
            let state = open(&base.join("hub"), &repo.main_root).await?;
            Ok(Self {
                _root,
                base,
                repo,
                tree,
                state,
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claims_check_passes_a_renamed_file_listed_on_both_sides() -> TestResult {
        let fixture = Fixture::new().await?;
        let base = fixture.head()?;
        fs::rename(fixture.path("src/a/gone"), fixture.path("src/a/new"))?;

        let committed = fixture.commit(&["src/a/new", "src/a/gone"]).await??;

        assert_eq!(fixture.head()?, committed.sha);
        assert_eq!(fixture.commits_on(&base)?, "1");
        assert_eq!(
            fixture.git(&["show", "--no-renames", "--name-status", "--format=", "HEAD"])?,
            "D\tsrc/a/gone\nA\tsrc/a/new\n"
        );
        assert_eq!(fixture.git(&["status", "--porcelain"])?, "");
        let intents = fixture.records("commit.intent")?;
        assert_eq!(intents.len(), 1, "{intents:?}");
        assert_eq!(intents[0]["base_head"], base.as_str());
        assert_eq!(intents[0]["tree"], committed.tree.as_str());
        let worktree = intents[0]["worktree"].as_str().ok_or("no worktree")?;
        assert_eq!(fixture.repo.main_root.join(worktree), fixture.tree.path);
        let done = fixture.records("commit.done")?;
        assert_eq!(done, [json!({"task": TASK, "oid": committed.sha.as_str()})]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claims_check_commits_a_claimed_folder_replaced_by_a_link() -> TestResult {
        let fixture = Fixture::new().await?;
        fs::remove_dir_all(fixture.path("src/a"))?;
        // Its target has a file with the name of a deleted one.
        fixture.write("../elsewhere/kept", "another text\n")?;
        std::os::unix::fs::symlink("../../elsewhere", fixture.path("src/a"))?;

        fixture
            .commit(&["src/a", "src/a/gone", "src/a/kept"])
            .await??;

        assert_eq!(
            fixture.git(&["show", "--no-renames", "--name-status", "--format=", "HEAD"])?,
            "A\tsrc/a\nD\tsrc/a/gone\nD\tsrc/a/kept\n"
        );
        assert_eq!(fixture.git(&["status", "--porcelain"])?, "");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claims_check_commits_a_file_only_the_global_ignore_file_hides() -> TestResult {
        let name = "commits::claims_check_commits_a_file_only_the_global_ignore_file_hides";
        if !under_a_global_ignore_file(name)? {
            return Ok(());
        }
        let fixture = Fixture::new().await?;
        fixture.write("src/a/hidden", "new\n")?;

        fixture.commit(&["src/a/hidden"]).await??;

        assert_eq!(
            fixture.git(&["show", "--name-only", "--format=", "HEAD"])?,
            "src/a/hidden\n"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claims_check_takes_a_name_with_a_space_and_other_letters() -> TestResult {
        let fixture = Fixture::new().await?;
        let name = "src/a/caf\u{e9} \u{43c}\u{438}\u{440}";
        fixture.write(name, "new\n")?;
        let unlisted = format!("changed_paths_mismatch: {TASK} unlisted: {name}");
        fixture.refuses(&[], &unlisted).await?;

        fixture.commit(&[name]).await??;

        assert_eq!(
            fixture.git(&["show", "--name-only", "-z", "--format=", "HEAD"])?,
            format!("{name}\0")
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn claims_forged_by_a_hook_that_passes_are_named_and_stay() -> TestResult {
        let hide = "git update-index --assume-unchanged src/a/kept";
        for (script, named) in [
            (format!("echo more >> src/a/kept; {hide}"), "src/a/kept"),
            (
                "echo new > src/a/new; rm docs/page".to_owned(),
                "docs/page, src/a/new",
            ),
        ] {
            let fixture = Fixture::new().await?;
            let base = fixture.head()?;
            fixture.hook(&script)?;
            fixture.write("src/a/kept", "changed\n")?;

            let refused = fixture.commit(&["src/a/kept"]).await?;

            let Err(error @ CommitError::HookChanged { .. }) = refused else {
                return Err(format!("{script}: not refused: {refused:?}").into());
            };
            assert_eq!(error.code(), "pre_commit_failed");
            assert!(
                error.to_string().ends_with(&format!(": {named}")),
                "{error}"
            );
            assert_eq!(fixture.head()?, base);
            assert!(fixture.committed()?.is_empty());
            let kept = fs::read_to_string(fixture.path("src/a/kept"))?;
            assert_eq!(kept.contains("more"), named == "src/a/kept");
            assert_eq!(fixture.path("src/a/new").exists(), named != "src/a/kept");
        }
        Ok(())
    }

    /// A fixture whose hub made the commit of `src/a/new` and stopped after
    /// the record `kind`, and the commit it was on.
    async fn stopped(kind: &str) -> Result<(Fixture, ObjectId), Box<dyn Error>> {
        let fixture = Fixture::new().await?;
        let base = fixture.head()?;
        fixture.write("src/a/new", "new\n")?;
        fixture.commit(&["src/a/new"]).await??;
        let fixture = fixture.stopped_after(kind).await?;
        assert!(fixture.committed()?.is_empty(), "the step is not written");
        Ok((fixture, base))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_repeat_ends_with_one_commit_and_one_step() -> TestResult {
        for (kind, moved, again) in [
            ("commit.intent", false, false),
            ("commit.intent", true, false),
            ("commit.done", true, false),
            // A Run resumed after its report is dispatched once more, at the
            // head it finds.
            ("commit.intent", true, true),
        ] {
            let (fixture, base) = stopped(kind).await?;
            let made = fixture.head()?;
            if !moved {
                fixture.git(&["reset", "--quiet", base.as_str()])?;
            }
            if again {
                fixture.dispatched(RUN).await?;
            }

            let committed = fixture.commit(&["src/a/new"]).await??;

            let case = format!("{kind}, moved {moved}, again {again}");
            assert_eq!(fixture.commits_on(&base)?, "1", "{case}");
            assert_eq!(fixture.head()?, committed.sha, "{case}");
            if moved {
                assert_eq!(committed.sha, made, "{case}");
            }
            assert_eq!(fixture.committed()?.len(), 1, "{case}");
            let done = fixture.records("commit.done")?;
            assert_eq!(done.len(), 1, "{case}");
            assert_eq!(done[0]["oid"], committed.sha.as_str(), "{case}");
            assert_eq!(fixture.git(&["status", "--porcelain"])?, "", "{case}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_repeat_names_what_was_changed_after_the_commit_that_stands() -> TestResult {
        for (kind, again) in [
            ("commit.intent", false),
            ("commit.done", true),
            ("batch.step", false),
            ("batch.step", true),
        ] {
            let case = format!("{kind}, again {again}");
            let fixture = Fixture::new().await?;
            let base = fixture.head()?;
            fixture.write("src/a/new", "new\n")?;
            let made = fixture.commit(&["src/a/new"]).await??;
            let fixture = fixture.stopped_after(kind).await?;
            if again {
                fixture.dispatched(RUN).await?;
            }
            fixture.write("src/a/later", "later\n")?;
            fixture.write("docs/page", "changed\n")?;

            let refused = fixture.commit(&["src/a/new", "src/a/later"]).await?;

            assert_eq!(
                refused.map_err(|error| (error.code(), error.to_string())),
                Err((
                    "changes_after_commit",
                    format!(
                        "changes_after_commit: {TASK} commit {} stands, and these paths changed after it are not committed: docs/page, src/a/later",
                        made.sha.as_str()
                    )
                )),
                "{case}"
            );
            assert_eq!(fixture.head()?, made.sha, "{case}");
            assert_eq!(fixture.commits_on(&base)?, "1", "{case}");
            let steps = fixture.committed()?;
            assert_eq!(
                steps.last().ok_or("no step")?["ref"]["sha"],
                made.sha.as_str()
            );
            assert_eq!(fixture.records("commit.done")?.len(), 1, "{case}");
            assert!(fixture.path("src/a/later").is_file(), "{case}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_repeat_after_the_step_takes_the_commit_whatever_is_listed() -> TestResult {
        for again in [false, true] {
            let fixture = Fixture::new().await?;
            let base = fixture.head()?;
            fixture.write("src/a/new", "new\n")?;
            let made = fixture.commit(&["src/a/new"]).await??;
            if again {
                fixture.dispatched(RUN).await?;
            }

            for listed in [&["src/a/new"][..], &[], &["docs/page"]] {
                assert_eq!(fixture.commit(listed).await??, made, "{listed:?}");
            }

            assert_eq!(fixture.commits_on(&base)?, "1");
            // One for each time the Run reported.
            assert_eq!(fixture.committed()?.len(), 1 + usize::from(again));
            assert_eq!(fixture.records("commit.intent")?.len(), 1);
            assert_eq!(fixture.records("commit.done")?.len(), 1);
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_repeat_after_the_step_makes_no_second_commit_on_the_base() -> TestResult {
        let fixture = Fixture::new().await?;
        let base = fixture.head()?;
        fixture.write("src/a/new", "new\n")?;
        let made = fixture.commit(&["src/a/new"]).await??;
        fixture.git(&["reset", "--quiet", base.as_str()])?;

        let refused = fixture.commit(&["src/a/new"]).await?;

        assert!(
            matches!(
                &refused,
                Err(CommitError::HeadMoved { head, base: from, .. })
                    if *head == base && *from == made.sha
            ),
            "{refused:?}"
        );
        assert_eq!(fixture.head()?, base);
        assert_eq!(fixture.records("commit.intent")?.len(), 1);
        Ok(())
    }

    /// The hook holds the branch, so git cannot move it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_repeat_finds_the_intent_of_a_branch_that_could_not_move() -> TestResult {
        let fixture = Fixture::new().await?;
        let base = fixture.head()?;
        let branch = format!(".git/refs/heads/{}.lock", fixture.tree.branch);
        let lock = fixture.repo.main_root.join(branch);
        fixture.hook(&format!(": > '{}'", lock.display()))?;
        fixture.write("src/a/new", "new\n")?;

        let refused = fixture.commit(&["src/a/new"]).await?;

        assert!(matches!(refused, Err(CommitError::Git(_))), "{refused:?}");
        assert_eq!(fixture.head()?, base);
        assert_eq!(fixture.records("commit.intent")?.len(), 1, "written first");
        assert!(fixture.records("commit.done")?.is_empty());

        fs::remove_file(&lock)?;
        fixture.hook("exit 0")?;
        let committed = fixture.commit(&["src/a/new"]).await??;
        assert_eq!(fixture.commits_on(&base)?, "1");
        assert_eq!(fixture.head()?, committed.sha);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_repeat_compares_the_tree_and_the_parent_of_the_head() -> TestResult {
        for other_tree in [true, false] {
            let (fixture, base) = stopped("commit.intent").await?;
            let made = fixture.head()?;
            let (tree, parent) = if other_tree {
                (
                    format!("{}^{{tree}}", base.as_str()),
                    base.as_str().to_owned(),
                )
            } else {
                let empty = format!("{}^{{tree}}", base.as_str());
                let args = ["commit-tree", &empty, "-p", base.as_str(), "-m", "other"];
                let parent = fixture.git(&args)?.trim().to_owned();
                (format!("{}^{{tree}}", made.as_str()), parent)
            };
            let text = fixture.git(&["log", "-1", "--format=%B"])?;
            let text = text.trim_end();
            let args = ["commit-tree", &tree, "-p", &parent, "-m", text];
            let forged = fixture.git(&args)?.trim().to_owned();
            assert_eq!(
                fixture
                    .git(&["log", "-1", "--format=%B", &forged])?
                    .trim_end(),
                text
            );
            fixture.git(&["reset", "--quiet", &forged])?;

            let refused = fixture.commit(&["src/a/new"]).await?;

            assert!(
                matches!(
                    &refused,
                    Err(CommitError::HeadMoved { head, base: from, announced: true, .. })
                        if head.as_str() == forged && *from == base
                ),
                "another tree {other_tree}: {refused:?}"
            );
            assert!(fixture.committed()?.is_empty());
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_repeat_refuses_a_head_something_else_moved() -> TestResult {
        let other = &["commit", "--quiet", "--allow-empty", "-m", "by hand"][..];
        for (case, on_base, args) in [
            ("on the commit of the hub", false, other),
            ("beside it", true, other),
            (
                "with another text",
                false,
                &["commit", "--quiet", "--amend", "-m", "by hand"],
            ),
        ] {
            let (fixture, base) = stopped("commit.intent").await?;
            if on_base {
                fixture.git(&["reset", "--quiet", base.as_str()])?;
            }
            fixture.git(args)?;
            let before = fixture.stands()?;
            let head = fixture.head()?;

            let refused = fixture.commit(&["src/a/new"]).await?;

            assert_eq!(
                refused.map_err(|error| (error.code(), error.to_string())),
                Err((
                    "head_moved",
                    format!(
                        "head_moved: {TASK} HEAD {} is neither the recorded base {} nor its recorded commit",
                        head.as_str(),
                        base.as_str()
                    )
                )),
                "{case}"
            );
            assert_eq!(fixture.stands()?, before, "{case}");
            assert!(fixture.committed()?.is_empty(), "{case}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_repeat_of_another_run_starts_from_the_head_it_found() -> TestResult {
        let (fixture, base) = stopped("commit.intent").await?;
        let made = fixture.head()?;
        let other = "RUN-00000002";
        fixture.dispatched(other).await?;
        fixture.write("src/a/kept", "changed\n")?;

        let committed = fixture.commit_of(other, &["src/a/kept"]).await??;

        assert_eq!(fixture.commits_on(&base)?, "2");
        assert_eq!(
            fixture.git(&["rev-parse", "HEAD^"])?.trim(),
            made.as_str(),
            "the first commit stays"
        );
        assert_eq!(fixture.committed()?.len(), 1);
        assert_eq!(fixture.head()?, committed.sha);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_repeat_writes_the_done_record_beside_that_of_an_earlier_commit() -> TestResult {
        let fixture = Fixture::new().await?;
        let base = fixture.head()?;
        fixture.write("src/a/new", "new\n")?;
        let first = fixture.commit(&["src/a/new"]).await??;
        let other = "RUN-00000002";
        fixture.dispatched(other).await?;
        fixture.write("src/a/kept", "changed\n")?;
        let second = fixture.commit_of(other, &["src/a/kept"]).await??;
        let fixture = fixture.stopped_after("commit.intent").await?;

        let committed = fixture.commit_of(other, &["src/a/kept"]).await??;

        assert_eq!(committed, second);
        assert_eq!(fixture.commits_on(&base)?, "2");
        let done = fixture.records("commit.done")?;
        let done: Vec<_> = done.iter().map(|done| done["oid"].as_str()).collect();
        assert_eq!(done, [Some(first.sha.as_str()), Some(second.sha.as_str())]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_repeat_of_a_second_run_commits_its_own_work_after_the_first() -> TestResult {
        let fixture = Fixture::new().await?;
        let base = fixture.head()?;
        fixture.write("src/a/new", "new\n")?;
        let first = fixture.commit(&["src/a/new"]).await??;
        let other = "RUN-00000002";
        fixture.dispatched(other).await?;
        fixture.write("src/a/second", "new\n")?;

        let second = fixture.commit_of(other, &["src/a/second"]).await??;

        assert_ne!(second.sha, first.sha);
        assert_eq!(fixture.head()?, second.sha);
        assert_eq!(fixture.commits_on(&base)?, "2");
        assert_eq!(
            fixture.git(&["show", "--name-only", "--format=", "HEAD"])?,
            "src/a/second\n"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_repeat_commits_what_a_run_did_after_it_had_changed_nothing() -> TestResult {
        let fixture = Fixture::new().await?;
        let base = fixture.head()?;
        assert_eq!(fixture.commit(&[]).await??.sha, base);
        fixture.dispatched(RUN).await?;
        fixture.write("src/a/late", "new\n")?;

        let committed = fixture.commit(&["src/a/late"]).await??;

        assert_eq!(fixture.head()?, committed.sha);
        assert_eq!(fixture.commits_on(&base)?, "1");
        let steps = fixture.committed()?;
        let steps: Vec<_> = steps
            .iter()
            .map(|step| step["ref"]["sha"].as_str())
            .collect();
        assert_eq!(steps, [Some(base.as_str()), Some(committed.sha.as_str())]);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_repeat_refuses_a_head_moved_while_the_hook_ran() -> TestResult {
        let fixture = Fixture::new().await?;
        let base = fixture.head()?;
        fixture.hook(&format!(
            "unset GIT_OBJECT_DIRECTORY GIT_INDEX_FILE\n\
             git update-ref refs/heads/{} \"$(git commit-tree -p HEAD -m other 'HEAD^{{tree}}')\"",
            fixture.tree.branch
        ))?;
        fixture.write("src/a/new", "new\n")?;

        let refused = fixture.commit(&["src/a/new"]).await?;

        assert!(
            matches!(&refused, Err(CommitError::HeadMoved { base: from, .. }) if *from == base),
            "{refused:?}"
        );
        assert_eq!(fixture.commits_on(&base)?, "1", "only the other commit");
        assert!(fixture.records("commit.intent")?.is_empty());
        assert!(fixture.path("src/a/new").is_file());
        Ok(())
    }
}
