//! Committing the paths a Run's report lists, on the hub.
//!
//! The hub first checks that the Task worktree's pointer files still name
//! its own git directories, so its git reads no configuration the Run
//! wrote. It then stages exactly the reported paths, takes their tree,
//! runs the repository's pre-commit hook in a gate jail, checks the
//! pointer files again and commits that tree onto the Task branch with git
//! plumbing, so no repository code runs in the hub's process. Every git call of the
//! commit itself goes through `eawf_git::commit`; the hook's own git runs
//! inside the jail.
//!
//! The commit is a step of the Batch loop, so it is journalled as
//! `committed` with its commit and tree once it is made; recovery reads
//! that step to tell a committed Task from one whose work is still
//! uncommitted.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Child;

use eawf_git::GitError;
use eawf_git::commit::Trailers;
use eawf_git::worktree::{TaskWorktree, WorktreeError};
use eawf_jail::LaunchError;
#[cfg(target_os = "linux")]
use eawf_jail::{Confinement, env::HubEnv};
use eawf_model::keys::{BatchKey, RunKey, TaskKey};
use eawf_model::rows::RepoPath;
use eawf_store::error::StoreError;
use eawf_store::record::{BatchStepDone, CommittedRef, ObjectId};

use crate::journal;
use crate::repo_state::RepoState;

/// The shell text the gate jail runs: the repository's pre-commit hook,
/// through `git hook run` so it is found wherever the repository
/// configures it. The shared object store, named by `$1`, is read-only in
/// the jail, so the hook's own object writes go to a throwaway store under
/// the Run's `TMPDIR`, with the shared store as an alternate to read
/// from. The launcher discards standard error, so it joins standard
/// output.
const PRE_COMMIT: &str = "mkdir -p \"$TMPDIR/objects\" && \
    GIT_OBJECT_DIRECTORY=\"$TMPDIR/objects\" GIT_ALTERNATE_OBJECT_DIRECTORIES=\"$1\" \
    exec git hook run --ignore-missing pre-commit 2>&1";

/// Why the reported paths were not committed and journalled.
#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    /// git refused to stage or commit, as for a reported path that does
    /// not exist, a missing identity or a HEAD that moved.
    #[error(transparent)]
    Git(#[from] GitError),
    /// A pointer file of the Task worktree was changed, so the hub's git
    /// would read a configuration the Run wrote.
    #[error(transparent)]
    Worktree(#[from] WorktreeError),
    /// The reported paths hold no change against HEAD, so there is
    /// nothing to commit.
    #[error("nothing_to_commit: {task} reported no changed path")]
    Unchanged {
        /// The Task whose report it is.
        task: TaskKey,
    },
    /// The gate jail the pre-commit hook runs in did not start.
    #[error(transparent)]
    Jail(#[from] LaunchError),
    /// The pre-commit hook refused the commit.
    #[error("pre_commit_failed: {task} hook exited {}", status.map_or_else(|| "on a signal".to_owned(), |code| code.to_string()))]
    PreCommit {
        /// The Task whose report it is.
        task: TaskKey,
        /// The hook's exit status; `None` when a signal ended it.
        status: Option<i32>,
        /// What the hook printed, standard error included.
        output: String,
    },
    /// The hook's output could not be read to its end.
    #[error("cannot read the pre-commit hook: {0}")]
    Hook(String),
    /// git named a commit or tree that is not an object id.
    #[error("git named {0:?}, not an object id")]
    ObjectId(String),
    /// The blocking commit did not finish.
    #[error("the commit did not finish: {0}")]
    Joined(String),
    /// The commit was made but its step was not journalled.
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl CommitError {
    /// Returns the code a refused commit is recorded on its Run with.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unchanged { .. } => "nothing_to_commit",
            Self::Jail(_) => "jail_unavailable",
            Self::PreCommit { .. } | Self::Hook(_) => "pre_commit_failed",
            Self::Store(_) => "commit_unjournalled",
            Self::Git(_) | Self::Worktree(_) | Self::ObjectId(_) | Self::Joined(_) => {
                "commit_refused"
            }
        }
    }
}

/// The jail a Run's pre-commit hook runs in: on Linux the Run's own
/// bubblewrap jail, with the gate's proxy behind its socket. Off Linux the
/// jail back end refuses every launch, so the gate jail carries nothing.
#[derive(Debug)]
pub struct GateJail {
    /// The jail, whose workspace is the Task worktree the commit is made
    /// in.
    #[cfg(target_os = "linux")]
    pub jail: eawf_jail::RunJail,
    /// The hub's own environment, read by name only.
    #[cfg(target_os = "linux")]
    pub hub: HubEnv,
    /// How the hook is confined.
    #[cfg(target_os = "linux")]
    pub confinement: Confinement,
}

/// The commit one Run's report asks for.
#[derive(Debug)]
pub struct Reported {
    /// The Batch the Task belongs to, named by the `Batch:` trailer.
    pub batch: BatchKey,
    /// The Task, named by the `Task:` trailer.
    pub task: TaskKey,
    /// The Run whose report lists the paths.
    pub run: RunKey,
    /// The main checkout the Task worktree belongs to.
    pub main: PathBuf,
    /// The Task worktree the commit is made in.
    pub tree: TaskWorktree,
    /// The report's `changed_paths`, relative to the worktree.
    pub paths: Vec<RepoPath>,
    /// The commit message before its trailers.
    pub message: String,
}

/// Commits exactly the paths of `reported` in its Task worktree, after
/// the repository's pre-commit hook passed in `gate`, then journals the
/// `committed` step of its Batch in `state`. Every change the report does
/// not list stays unstaged in the worktree.
///
/// Returns the commit and its tree, as journalled.
///
/// # Errors
///
/// Returns [`CommitError::Worktree`] when a pointer file of the Task
/// worktree was changed, before anything is staged or after the hook ran;
/// [`CommitError::Git`] when git refuses to stage or commit, as for a
/// branch that moved after its head was read,
/// [`CommitError::Unchanged`] when the paths hold no change,
/// [`CommitError::Jail`] when the gate jail does not start,
/// [`CommitError::PreCommit`] when the hook exits other than 0,
/// [`CommitError::Hook`] when its output cannot be read,
/// [`CommitError::ObjectId`] for an id git prints out of form and
/// [`CommitError::Joined`] when the blocking call panicked; nothing is
/// committed then, and the reported paths stay staged. It returns
/// [`CommitError::Store`] when the step cannot be written; the commit
/// then stands without its step.
pub async fn commit_reported(
    state: &RepoState,
    reported: Reported,
    gate: GateJail,
) -> Result<CommittedRef, CommitError> {
    let Reported {
        batch,
        task,
        run,
        main,
        tree,
        paths,
        message,
    } = reported;
    let (step_batch, step_task) = (batch.clone(), task.clone());
    let committed = tokio::task::spawn_blocking(move || {
        eawf_git::worktree::verify_pointers(&tree, &main)?;
        let root = &tree.path;
        if !eawf_git::commit::stage_exactly(root, &paths)? {
            return Err(CommitError::Unchanged { task });
        }
        // The hook runs with the worktree's index and HEAD writable, so the
        // commit takes its tree and parent from before it, and the pointers
        // are checked again after it.
        let snapshot = eawf_git::commit::snapshot(root, &tree.branch)?;
        let objects = eawf_git::commit::object_dir(root)?;
        pre_commit(&gate, root, &task, &objects)?;
        eawf_git::worktree::verify_pointers(&tree, &main)?;
        let trailers = Trailers {
            batch: &batch,
            task: &task,
        };
        Ok(eawf_git::commit::commit_snapshot(
            root,
            &tree.branch,
            &snapshot,
            &message,
            trailers,
        )?)
    })
    .await
    .map_err(|error| CommitError::Joined(error.to_string()))??;
    let committed = CommittedRef {
        sha: ObjectId::try_from(committed.sha)
            .map_err(|error| CommitError::ObjectId(error.value))?,
        tree: ObjectId::try_from(committed.tree)
            .map_err(|error| CommitError::ObjectId(error.value))?,
    };
    journal::append(
        state,
        step_batch,
        Some(step_task),
        Some(run),
        BatchStepDone::Committed(committed.clone()),
    )
    .await?;
    Ok(committed)
}

/// The arguments of `sh` that run [`PRE_COMMIT`] with the shared object
/// store `objects` as `$1`.
fn pre_commit_args(objects: &Path) -> [OsString; 4] {
    [
        "-c".into(),
        PRE_COMMIT.into(),
        "sh".into(),
        objects.as_os_str().to_owned(),
    ]
}

/// Runs the pre-commit hook of `task`'s worktree in `gate`, whose
/// workspace is that worktree, with `objects` the shared object store.
///
/// # Errors
///
/// As [`settle`], and [`CommitError::Jail`] when the jail does not start.
#[cfg(target_os = "linux")]
fn pre_commit(
    gate: &GateJail,
    _root: &Path,
    task: &TaskKey,
    objects: &Path,
) -> Result<(), CommitError> {
    let child = eawf_jail::launch(
        &gate.jail,
        &gate.hub,
        "sh".as_ref(),
        &pre_commit_args(objects),
        gate.confinement,
    )?;
    settle(child, task)
}

/// Runs the pre-commit hook of `task`'s worktree `root` through this
/// host's jail launcher, with `objects` the shared object store.
///
/// # Errors
///
/// As [`settle`], and [`CommitError::Jail`] when the jail does not start,
/// which off Linux is every time until its back end launches commands.
#[cfg(not(target_os = "linux"))]
fn pre_commit(
    _gate: &GateJail,
    root: &Path,
    task: &TaskKey,
    objects: &Path,
) -> Result<(), CommitError> {
    let mut command = eawf_layout::process::command("sh");
    command.args(pre_commit_args(objects)).current_dir(root);
    settle(eawf_jail::launch(&command)?, task)
}

/// Waits for the hook `child` of `task` to end, its input closed.
///
/// # Errors
///
/// Returns [`CommitError::PreCommit`] when it exits other than 0 and
/// [`CommitError::Hook`] when its output cannot be read.
fn settle(mut child: Child, task: &TaskKey) -> Result<(), CommitError> {
    drop(child.stdin.take());
    let output = child
        .wait_with_output()
        .map_err(|error| CommitError::Hook(error.to_string()))?;
    if output.status.success() {
        return Ok(());
    }
    Err(CommitError::PreCommit {
        task: task.clone(),
        status: output.status.code(),
        output: String::from_utf8_lossy(&output.stdout).into_owned(),
    })
}

// The hub fixture these tests use is built on Linux only.
#[cfg(all(test, target_os = "linux"))]
mod tests {
    use std::collections::BTreeSet;
    use std::error::Error;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::Stdio;

    use eawf_git::worktree::{TaskWorktree, WorktreeError};
    use eawf_jail::credential::{Credential, Provider};
    use eawf_jail::{Confinement, Limits, RunJail, Workspace};
    use eawf_model::rows::RepoPath;
    use tempfile::TempDir;

    use super::{CommitError, GateJail, Reported, commit_reported, pre_commit};
    use crate::repo_state::RepoState;
    use crate::worker::supervise::tests::{Fixture, SUBSCRIPTION, TASK, TestResult, scenario};

    const RUN: &str = "RUN-00000001";

    /// A hub over the fixture repository with the Task worktree made, and
    /// the folders of the Run whose report is committed.
    struct Committing {
        fixture: Fixture,
        state: std::sync::Arc<RepoState>,
        tree: TaskWorktree,
        folders: TempDir,
    }

    impl Committing {
        async fn new() -> Result<Self, Box<dyn Error>> {
            let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
            let state = crate::resolve::repo_for(&fixture.hub, &fixture.main)
                .await
                .map_err(|refusal| format!("{refusal:?}"))?;
            let tree = eawf_git::worktree::ensure(
                &fixture.main,
                &state.repo().worktree("abc-0001"),
                &TASK.parse()?,
            )?;
            Ok(Self {
                fixture,
                state,
                tree,
                folders: tempfile::tempdir()?,
            })
        }

        /// The Run's temporary folder, `TMPDIR` of the hook.
        fn run_tmp(&self) -> PathBuf {
            self.folders.path().join("tmp")
        }

        /// The gate jail over the Task worktree, with the jail off as in
        /// every hub test.
        fn gate(&self) -> Result<GateJail, Box<dyn Error>> {
            self.gate_confined(Confinement::Off)
        }

        /// The gate jail over the Task worktree, confined as `confinement`.
        /// The jail binds the proxy socket, so a stand-in file holds its
        /// place, and `systemd-run --user` reaches the user's manager
        /// through the two variables it needs.
        fn gate_confined(&self, confinement: Confinement) -> Result<GateJail, Box<dyn Error>> {
            let base = self.folders.path();
            for folder in ["home", "tmp", "cache", "operator"] {
                fs::create_dir_all(base.join(folder))?;
            }
            fs::write(base.join("proxy.sock"), "")?;
            let hub = ["DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"]
                .into_iter()
                .filter_map(|name| Some((name.into(), std::env::var_os(name)?)))
                .collect();
            let scope = format!(
                "eawf-test-commit-{}-{}",
                std::process::id(),
                self.folders
                    .path()
                    .file_name()
                    .ok_or("no folder name")?
                    .to_string_lossy()
            );
            Ok(GateJail {
                jail: RunJail {
                    run: RUN.parse()?,
                    operator_home: base.join("operator"),
                    run_home: base.join("home"),
                    run_tmp: self.run_tmp(),
                    proxy_socket: base.join("proxy.sock"),
                    relay: None,
                    main_checkout: self.fixture.main.clone(),
                    workspace: Workspace::Worktree {
                        path: self.tree.path.clone(),
                        git_admin: self.tree.git_dir.clone(),
                    },
                    toolchain_dirs: Vec::new(),
                    toolchain_cache: base.join("cache"),
                    credential: Credential::ApiKey(Provider::Claude),
                    limits: Limits {
                        memory_max_bytes: 1 << 30,
                        tasks_max: 256,
                    },
                    scope,
                },
                hub,
                confinement,
            })
        }

        fn reported(&self, paths: &[&str]) -> Result<Reported, Box<dyn Error>> {
            Ok(Reported {
                batch: "BAT-0001".parse()?,
                task: TASK.parse()?,
                run: RUN.parse()?,
                main: self.fixture.main.clone(),
                tree: self.tree.clone(),
                paths: paths
                    .iter()
                    .map(|path| RepoPath::try_from((*path).to_owned()))
                    .collect::<Result<_, _>>()?,
                message: "feat: do the work\n\nThe work.".to_owned(),
            })
        }

        /// Installs `script` as the repository's pre-commit hook.
        fn hook(&self, script: &str) -> TestResult {
            let hook = self
                .fixture
                .main
                .join(".git")
                .join("hooks")
                .join("pre-commit");
            fs::create_dir_all(hook.parent().ok_or("no parent")?)?;
            fs::write(&hook, script)?;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
            Ok(())
        }

        fn git(&self, args: &[&str]) -> Result<String, Box<dyn Error>> {
            git_in(&self.tree.path, args)
        }

        /// Writes the executable `script` at `path`.
        fn program(path: &Path, script: &str) -> TestResult {
            fs::create_dir_all(path.parent().ok_or("no parent")?)?;
            fs::write(path, script)?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
            Ok(())
        }

        fn batch_steps(&self) -> Result<Vec<serde_json::Value>, Box<dyn Error>> {
            Ok(self
                .fixture
                .records()?
                .into_iter()
                .filter(|record| record["kind"] == "batch.step")
                .map(|record| record["data"].clone())
                .collect())
        }
    }

    /// Runs the test's own git in `dir`; the repository's programs stay
    /// off, so a test that configures them sees only the hub's runs.
    fn git_in(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let output = eawf_layout::process::command("git")
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
            ])
            .args(args)
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    /// Every file under `dir`, relative to it.
    fn files(dir: &Path) -> Result<BTreeSet<PathBuf>, Box<dyn Error>> {
        let mut found = BTreeSet::new();
        let mut pending = vec![dir.to_path_buf()];
        while let Some(folder) = pending.pop() {
            for entry in fs::read_dir(&folder)? {
                let path = entry?.path();
                if path.is_dir() {
                    pending.push(path);
                } else {
                    found.insert(path.strip_prefix(dir)?.to_path_buf());
                }
            }
        }
        Ok(found)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_commits_reported_paths_only_with_one_batch_and_one_task_trailer() -> TestResult {
        let committing = Committing::new().await?;
        let base = committing.git(&["rev-parse", "HEAD"])?;
        let root = &committing.tree.path;
        fs::write(root.join("listed.txt"), "listed\n")?;
        let mut ignore = fs::read_to_string(root.join(".gitignore"))?;
        ignore.push_str("# unreported\n");
        fs::write(root.join(".gitignore"), ignore)?;
        committing.git(&["add", ".gitignore"])?;

        let committed = commit_reported(
            &committing.state,
            committing.reported(&["listed.txt"])?,
            committing.gate()?,
        )
        .await?;

        assert_eq!(committing.git(&["rev-parse", "HEAD^"])?, base);
        assert_eq!(
            committing.git(&["show", "--name-only", "--format=", "HEAD"])?,
            "listed.txt\n"
        );
        assert_eq!(
            committing.git(&["log", "-1", "--format=%(trailers:only,unfold)"])?,
            "Batch: BAT-0001\nTask: ABC-0001\n\n"
        );
        assert_eq!(
            committing.git(&["status", "--porcelain=v1", "--untracked-files=all"])?,
            " M .gitignore\n",
            "the unreported change stays unstaged"
        );
        let steps = committing.batch_steps()?;
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert_eq!(steps[0]["step"], "committed");
        assert_eq!(steps[0]["task"], TASK);
        assert_eq!(steps[0]["ref"]["sha"], committed.sha.as_str());
        assert_eq!(steps[0]["ref"]["tree"], committed.tree.as_str());
        assert_eq!(
            committing.git(&["rev-parse", "HEAD", "HEAD^{tree}"])?,
            format!("{}\n{}\n", committed.sha.as_str(), committed.tree.as_str())
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn precommit_jailed_store_unchanged_over_the_reported_paths() -> TestResult {
        let committing = Committing::new().await?;
        committing.hook(
            "#!/bin/sh\nset -e\n\
             test \"$(git diff --cached --name-only)\" = listed.txt\n\
             echo stub | git hash-object -w --stdin\n",
        )?;
        let root = &committing.tree.path;
        fs::write(root.join("listed.txt"), "listed\n")?;
        fs::write(root.join("unlisted.txt"), "unlisted\n")?;
        let reported = committing.reported(&["listed.txt"])?;
        assert!(eawf_git::commit::stage_exactly(root, &reported.paths)?);
        let store = eawf_git::commit::object_dir(root)?;
        let before = files(&store)?;

        pre_commit(&committing.gate()?, root, &reported.task, &store)?;

        assert_eq!(
            files(&store)?,
            before,
            "the shared object store is unchanged"
        );
        assert!(
            !files(&committing.run_tmp().join("objects"))?.is_empty(),
            "the hook's object went to the throwaway store"
        );
        Ok(())
    }

    /// The same hook runs with the jail off and then in the bubblewrap gate
    /// jail. It marks its run in its `TMPDIR`, writes an object, then writes
    /// into the main checkout, which only the jail makes read-only.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn precommit_jailed_store_unchanged_and_confined_under_bwrap() -> TestResult {
        let committing = Committing::new().await?;
        let escape = committing.fixture.main.join("hook-escape");
        committing.hook(&format!(
            "#!/bin/sh\nset -e\n\
             echo ran > \"$TMPDIR/hook-ran\"\n\
             echo stub | git hash-object -w --stdin\n\
             echo escaped > '{}'\n",
            escape.display()
        ))?;
        let root = &committing.tree.path;
        fs::write(root.join("listed.txt"), "listed\n")?;
        let reported = committing.reported(&["listed.txt"])?;
        assert!(eawf_git::commit::stage_exactly(root, &reported.paths)?);
        let store = eawf_git::commit::object_dir(root)?;
        let ran = committing.run_tmp().join("hook-ran");

        let unjailed = committing.gate_confined(Confinement::Off)?;
        pre_commit(&unjailed, root, &reported.task, &store)?;
        assert!(
            ran.is_file() && escape.is_file(),
            "unjailed, the hook escapes"
        );
        fs::remove_file(&ran)?;
        fs::remove_file(&escape)?;
        let before = files(&store)?;

        let jailed = committing.gate_confined(Confinement::Jail)?;
        let refused = pre_commit(&jailed, root, &reported.task, &store);

        let Err(CommitError::PreCommit { status, output, .. }) = refused else {
            return Err(format!("the jailed hook was not refused: {refused:?}").into());
        };
        assert_ne!(status, Some(0));
        assert!(output.contains("Read-only file system"), "{output}");
        assert!(ran.is_file(), "the hook ran in the jail");
        assert!(!escape.exists(), "the jail kept the hook in its workspace");
        assert_eq!(
            files(&store)?,
            before,
            "the shared object store is unchanged"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failing_pre_commit_hook_refuses_the_commit_and_journals_nothing() -> TestResult {
        let committing = Committing::new().await?;
        committing.hook("#!/bin/sh\necho refused by the stub\nexit 3\n")?;
        let base = committing.git(&["rev-parse", "HEAD"])?;
        fs::write(committing.tree.path.join("listed.txt"), "listed\n")?;

        let refused = commit_reported(
            &committing.state,
            committing.reported(&["listed.txt"])?,
            committing.gate()?,
        )
        .await;

        let Err(CommitError::PreCommit { status, output, .. }) = refused else {
            return Err(format!("not refused by the hook: {refused:?}").into());
        };
        assert_eq!(status, Some(3));
        assert_eq!(output, "refused by the stub\n");
        assert_eq!(committing.git(&["rev-parse", "HEAD"])?, base);
        assert!(committing.batch_steps()?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_commit_refuses_a_redirected_worktree() -> TestResult {
        let committing = Committing::new().await?;
        let main = &committing.fixture.main;
        let branch = format!("refs/heads/{}", committing.tree.branch);
        let base = git_in(main, &["rev-parse", &branch])?;
        let index = fs::read(committing.tree.git_dir.join("index"))?;
        let root = &committing.tree.path;
        fs::write(root.join("listed.txt"), "listed\n")?;
        // A git directory the Run made, whose configuration runs a program.
        let folder = committing.folders.path();
        let marker = folder.join("fsmonitor-ran");
        let fsmonitor = folder.join("fsmonitor");
        Committing::program(
            &fsmonitor,
            &format!("#!/bin/sh\necho ran > '{}'\n", marker.display()),
        )?;
        let decoy = folder.join("decoy");
        fs::create_dir_all(&decoy)?;
        git_in(&decoy, &["init", "--quiet"])?;
        let program = fsmonitor.to_string_lossy();
        git_in(&decoy, &["config", "core.fsmonitor", &program])?;
        let dot_git = root.join(".git");
        fs::write(
            &dot_git,
            format!("gitdir: {}\n", decoy.join(".git").display()),
        )?;

        let refused = commit_reported(
            &committing.state,
            committing.reported(&["listed.txt"])?,
            committing.gate()?,
        )
        .await;

        let Err(CommitError::Worktree(WorktreeError::Redirected { file })) = refused else {
            return Err(format!("the redirected worktree was not refused: {refused:?}").into());
        };
        assert_eq!(file, dot_git);
        assert_eq!(
            fs::read(committing.tree.git_dir.join("index"))?,
            index,
            "the index is unchanged"
        );
        assert_eq!(git_in(main, &["rev-parse", &branch])?, base, "no commit");
        assert!(!marker.exists(), "the Run's fsmonitor program ran");
        assert!(committing.batch_steps()?.is_empty());
        Ok(())
    }

    /// A Run that pointed its worktree's HEAD at the main checkout's branch
    /// leaves the next Run of the Task, which makes the worktree again,
    /// refused, and the main checkout's branch where it was.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_commit_refuses_a_retried_run_whose_worktree_head_names_main() -> TestResult {
        let committing = Committing::new().await?;
        let main = &committing.fixture.main;
        let main_branch = git_in(main, &["symbolic-ref", "HEAD"])?;
        let main_branch = main_branch.trim();
        let before = git_in(main, &["rev-parse", main_branch])?;
        let head = committing.tree.git_dir.join("HEAD");
        fs::write(&head, format!("ref: {main_branch}\n"))?;
        fs::write(committing.tree.path.join("listed.txt"), "listed\n")?;

        let again = eawf_git::worktree::ensure(main, &committing.tree.path, &TASK.parse()?);
        if let Ok(tree) = &again {
            let mut reported = committing.reported(&["listed.txt"])?;
            reported.tree = tree.clone();
            let _ = commit_reported(&committing.state, reported, committing.gate()?).await;
        }

        assert_eq!(
            git_in(main, &["rev-parse", main_branch])?,
            before,
            "the main checkout's branch moved"
        );
        assert!(
            matches!(&again, Err(WorktreeError::Redirected { file }) if *file == head),
            "{again:?}"
        );
        Ok(())
    }

    /// The gate jail binds the admin entry writable, so the hook can point
    /// HEAD elsewhere after the first check; the commit checks again and
    /// moves no branch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_commit_refuses_a_pre_commit_hook_that_rewrites_head() -> TestResult {
        let committing = Committing::new().await?;
        let main = &committing.fixture.main;
        let main_branch = git_in(main, &["symbolic-ref", "HEAD"])?;
        let main_branch = main_branch.trim().to_owned();
        let task_branch = format!("refs/heads/{}", committing.tree.branch);
        let refs = [main_branch.as_str(), task_branch.as_str()];
        let before = git_in(main, &[&["rev-parse"][..], &refs].concat())?;
        let head = committing.tree.git_dir.join("HEAD");
        committing.hook(&format!(
            "#!/bin/sh\necho 'ref: {main_branch}' > '{}'\n",
            head.display()
        ))?;
        fs::write(committing.tree.path.join("listed.txt"), "listed\n")?;

        let refused = commit_reported(
            &committing.state,
            committing.reported(&["listed.txt"])?,
            committing.gate()?,
        )
        .await;

        assert_eq!(
            git_in(main, &[&["rev-parse"][..], &refs].concat())?,
            before,
            "a branch moved"
        );
        let Err(CommitError::Worktree(WorktreeError::Redirected { file })) = refused else {
            return Err(format!("the rewritten HEAD was not refused: {refused:?}").into());
        };
        assert_eq!(file, head);
        assert!(committing.batch_steps()?.is_empty());
        Ok(())
    }

    /// The pre-commit hook is the one program the commit runs, in the gate
    /// jail and the Run's environment, which names `EAWF_RUN`; the hook
    /// marks a run outside it apart.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_commit_runs_no_fsmonitor_program_or_hook() -> TestResult {
        let committing = Committing::new().await?;
        let main = &committing.fixture.main;
        let base = committing.git(&["rev-parse", "HEAD"])?;
        let folder = committing.folders.path();
        let hooks = folder.join("hooks");
        let marker = |name: &str| folder.join(format!("{name}-ran"));
        let gate_ran = committing.run_tmp().join("pre-commit-gate");
        Committing::program(
            &hooks.join("pre-commit"),
            &format!(
                "#!/bin/sh\nif [ -n \"$EAWF_RUN\" ]; then echo gate > '{}'; \
                 else echo hub > '{}'; fi\n",
                gate_ran.display(),
                marker("pre-commit").display()
            ),
        )?;
        for name in ["fsmonitor", "post-commit", "reference-transaction"] {
            let path = if name == "fsmonitor" {
                folder.join(name)
            } else {
                hooks.join(name)
            };
            Committing::program(
                &path,
                &format!("#!/bin/sh\necho ran > '{}'\n", marker(name).display()),
            )?;
        }
        let fsmonitor = folder.join("fsmonitor").to_string_lossy().into_owned();
        git_in(main, &["config", "core.fsmonitor", &fsmonitor])?;
        let hooks_path = hooks.to_string_lossy().into_owned();
        git_in(main, &["config", "core.hooksPath", &hooks_path])?;
        fs::write(committing.tree.path.join("listed.txt"), "listed\n")?;

        commit_reported(
            &committing.state,
            committing.reported(&["listed.txt"])?,
            committing.gate()?,
        )
        .await?;

        assert_eq!(committing.git(&["rev-parse", "HEAD^"])?, base);
        assert_eq!(
            committing.git(&["show", "--name-only", "--format=", "HEAD"])?,
            "listed.txt\n"
        );
        assert!(
            gate_ran.is_file(),
            "the gate ran the configured pre-commit hook"
        );
        for name in [
            "fsmonitor",
            "pre-commit",
            "post-commit",
            "reference-transaction",
        ] {
            assert!(!marker(name).exists(), "the hub ran {name}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn commit_reported_refuses_a_missing_path_and_no_change_and_journals_nothing()
    -> TestResult {
        let committing = Committing::new().await?;

        let missing = commit_reported(
            &committing.state,
            committing.reported(&["absent.txt"])?,
            committing.gate()?,
        )
        .await;
        assert!(matches!(missing, Err(CommitError::Git(_))), "{missing:?}");

        let none = commit_reported(
            &committing.state,
            committing.reported(&[])?,
            committing.gate()?,
        )
        .await;
        assert!(
            matches!(none, Err(CommitError::Unchanged { .. })),
            "{none:?}"
        );
        assert!(committing.batch_steps()?.is_empty());
        Ok(())
    }
}
