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

#[cfg(target_os = "linux")]
use std::collections::BTreeMap;
#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::time::Duration;

use eawf_git::GitError;
use eawf_git::commit::{StageError, Trailers};
use eawf_git::worktree::{TaskWorktree, WorktreeError};
use eawf_jail::LaunchError;
#[cfg(target_os = "linux")]
use eawf_jail::{Confinement, env::HubEnv};
use eawf_model::keys::{BatchKey, RunKey, TaskKey};
use eawf_model::rows::RepoPath;
use eawf_store::error::StoreError;
use eawf_store::record::{BatchStepDone, CommittedRef, ObjectId, RequestStamp};
use tokio::io::AsyncReadExt as _;

use crate::jail::record::Unrecorded;
use crate::journal;
use crate::repo_state::RepoState;

/// The shell text the gate jail runs: the repository's pre-commit hook,
/// through `git hook run` so it is found wherever the repository
/// configures it. The shared object store, named by `$1`, is read-only in
/// the jail, so the hook's own object writes go to a throwaway store in the
/// gate's home, with the shared store as an alternate to read from. git
/// does not check a loose object against its name, so the throwaway store
/// must stand where no worker can write: an object planted there would show
/// the hook other content than the hub commits. `$2` is [`IGNORE_MISSING`] or empty. The launcher discards
/// standard error, so it joins standard output.
const PRE_COMMIT: &str = "mkdir -p \"$HOME/objects\" && \
    GIT_OBJECT_DIRECTORY=\"$HOME/objects\" GIT_ALTERNATE_OBJECT_DIRECTORIES=\"$1\" \
    exec git hook run $2 pre-commit 2>&1";

/// The option of `git hook run` that lets a missing hook pass.
const IGNORE_MISSING: &str = "--ignore-missing";

/// How long a pre-commit hook may run.
pub const HOOK_LIMIT: Duration = Duration::from_secs(10 * 60);

/// How much of a hook's output the hub keeps from its start, and as much
/// again from its end.
const OUTPUT_KEPT: usize = 32 * 1024;

/// How often the hub looks whether a hook whose output ended has exited.
const EXIT_POLL: Duration = Duration::from_millis(20);

/// The settings the hook's git takes from the hub's own git, each as the
/// type option of `git config` and its name: the jail shows no
/// configuration file of the operator's home.
#[cfg(target_os = "linux")]
const HANDED_ON: [(&str, &str); 3] = [
    ("--no-type", "user.name"),
    ("--no-type", "user.email"),
    ("--type=path", "core.hooksPath"),
];

/// Why the reported paths were not committed and journalled.
#[derive(Debug, thiserror::Error)]
pub enum CommitError {
    /// git refused to stage or commit, as for a reported path that does
    /// not exist, a missing identity or a HEAD that moved.
    #[error(transparent)]
    Git(#[from] GitError),
    /// A reported path was not staged, as for one with a git filter that
    /// runs a program.
    #[error(transparent)]
    Stage(StageError),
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
        /// What the hook printed, standard error included; the middle of a
        /// long output is left out.
        output: String,
    },
    /// The hook's output could not be read to its end.
    #[error("cannot read the pre-commit hook: {0}")]
    Hook(String),
    /// The hook was still running at its time limit and was stopped.
    #[error("pre_commit_failed: {task} hook ran longer than {} s and was stopped", limit.as_secs())]
    HookTimedOut {
        /// The Task whose report it is.
        task: TaskKey,
        /// The limit.
        limit: Duration,
    },
    /// The worktree no longer holds, as an executable file with content, the
    /// hook its HEAD has, so git would skip it.
    #[error("pre_commit_failed: the worktree's hook {} is missing, empty or not executable, and HEAD has it", hook.display())]
    HookDisabled {
        /// The hook, relative to the worktree.
        hook: PathBuf,
    },
    /// The worktree's hook was changed and the report does not list it.
    #[error("pre_commit_failed: the worktree's hook {} was changed and the report does not list it", hook.display())]
    HookUnreported {
        /// The hook, relative to the worktree.
        hook: PathBuf,
    },
    /// The main checkout has a hook the worktree's HEAD does not have, as one
    /// git does not track or one of a later commit, and the worktree not the
    /// same one, so git would run none there or one the Run wrote. A hook
    /// a tool generates, as Husky does, is in the checkout it was generated
    /// in alone.
    #[error("pre_commit_failed: the main checkout runs the hook {}, which the Task's last commit does not have, and the Task worktree does not have it either, or not the same one with the same untracked files beside it", hook.display())]
    HookOnlyInMain {
        /// The hook, relative to the checkout.
        hook: PathBuf,
    },
    /// The main checkout runs a hook of another folder than the one git takes
    /// the worktree's hooks from, so git would run another hook or none there.
    #[error("pre_commit_failed: the main checkout runs the hook {}, and git takes the hooks of the Task worktree from another folder; set core.hooksPath in the repository's shared configuration, with git config --local, and not in config.worktree or for one checkout alone", hook.display())]
    HookElsewhere {
        /// The hook, as the main checkout's configuration names it.
        hook: PathBuf,
    },
    /// The git configuration of the main checkout defines a pre-commit hook
    /// that the one of the worktree does not, so git would not run it there.
    #[error(
        "pre_commit_failed: the git configuration of the main checkout defines the pre-commit hook {name}, and that of the Task worktree does not have it with the same command; define it in the repository's shared configuration, with git config --local, and not in config.worktree or for one checkout alone"
    )]
    HookNotConfigured {
        /// The hook's name, as in `hook.<name>.command`.
        name: String,
    },
    /// A refusal of the Run or of the hook was not recorded.
    #[error(transparent)]
    Unrecorded(#[from] Unrecorded),
    /// The Run was cancelled before the commit was made.
    #[error("the Run was cancelled before its commit was made")]
    Cancelled {
        /// The cancel request.
        request: RequestStamp,
    },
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

impl From<StageError> for CommitError {
    fn from(error: StageError) -> Self {
        match error {
            StageError::Git(error) => Self::Git(error),
            StageError::Filtered { .. } | StageError::InProgress { .. } => Self::Stage(error),
        }
    }
}

impl CommitError {
    /// Returns the code a refused commit is recorded on its Run with.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::Unchanged { .. } => "nothing_to_commit",
            Self::Jail(_) => "jail_unavailable",
            Self::PreCommit { .. }
            | Self::Hook(_)
            | Self::HookTimedOut { .. }
            | Self::HookDisabled { .. }
            | Self::HookOnlyInMain { .. }
            | Self::HookElsewhere { .. }
            | Self::HookNotConfigured { .. }
            | Self::HookUnreported { .. } => "pre_commit_failed",
            Self::Unrecorded(_) => "denial_unrecorded",
            Self::Cancelled { .. } => "commit_cancelled",
            Self::Store(_) => "commit_unjournalled",
            Self::Stage(StageError::Filtered { .. }) => "commit_filtered",
            Self::Git(_)
            | Self::Stage(_)
            | Self::Worktree(_)
            | Self::ObjectId(_)
            | Self::Joined(_) => "commit_refused",
        }
    }
}

/// The jail a Run's pre-commit hook runs in: on Linux a bubblewrap jail
/// with no provider credential, a home of its own and the gate's own proxy
/// behind its socket. Off Linux the jail back end refuses every launch, so
/// the gate jail carries the time limit alone.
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
    /// How long the hook may run, [`HOOK_LIMIT`] for a Run's commit.
    pub limit: Duration,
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
/// not list stays unstaged in the worktree. When `cancelled` gives a
/// request before the hook passed, the hook is stopped with everything it
/// started and nothing is committed. Once the hook passed, `sealed` stops
/// the gate's proxy and tells whether every refusal was recorded; it is
/// dropped before this returns, called or not.
///
/// Returns the commit and its tree, as journalled.
///
/// # Errors
///
/// Returns [`CommitError::Worktree`] when a pointer file of the Task
/// worktree was changed, before anything is staged or after the hook ran;
/// [`CommitError::Stage`] when a reported path has a git filter that runs a
/// program or an operation such as a rebase is under way in the worktree;
/// [`CommitError::Git`] when git refuses to stage or commit, as for a
/// branch that moved after its head was read,
/// [`CommitError::Unchanged`] when the paths hold no change,
/// [`CommitError::Jail`] when the gate jail does not start,
/// [`CommitError::PreCommit`] when the hook exits other than 0,
/// [`CommitError::Hook`] when its output cannot be read,
/// [`CommitError::HookTimedOut`] when it runs past the gate's limit,
/// [`CommitError::HookDisabled`] and [`CommitError::HookUnreported`] when
/// the worktree's own hook was put out of use or changed without a report,
/// [`CommitError::HookOnlyInMain`] when the main checkout has a hook the
/// worktree does not have, [`CommitError::HookElsewhere`] when it takes its
/// hook from another folder, [`CommitError::HookNotConfigured`] when its git
/// configuration defines one the worktree's does not,
/// [`CommitError::Unrecorded`] when `sealed` says so,
/// [`CommitError::Cancelled`] for a cancel,
/// [`CommitError::ObjectId`] for an id git prints out of form and
/// [`CommitError::Joined`] when the blocking call panicked; nothing is
/// committed then, and the reported paths stay staged. It returns
/// [`CommitError::Store`] when the step cannot be written; the commit
/// then stands without its step.
pub async fn commit_reported(
    state: &RepoState,
    reported: Reported,
    gate: GateJail,
    cancelled: impl Future<Output = RequestStamp>,
    sealed: impl FnOnce() -> Result<(), Unrecorded>,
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
    let joined = |error: tokio::task::JoinError| CommitError::Joined(error.to_string());
    let (stage_main, stage_tree, stage_task) = (main.clone(), tree.clone(), task.clone());
    let (gate, args, snapshot) = tokio::task::spawn_blocking(move || {
        eawf_git::worktree::verify_pointers(&stage_tree, &stage_main)?;
        // The worker is gone, and a git killed with it or before it may have
        // left a lock.
        eawf_git::worktree::clear_own_locks(&stage_tree);
        let root = &stage_tree.path;
        if !eawf_git::commit::stage_exactly(root, &paths)? {
            return Err(CommitError::Unchanged { task: stage_task });
        }
        // The hook runs with the worktree's index and HEAD writable, so the
        // commit takes its tree and parent from before it, and the pointers
        // are checked again after it.
        let snapshot = eawf_git::commit::snapshot(root, &stage_tree.branch)?;
        let objects = eawf_git::commit::object_dir(root)?;
        let args = prepare(&gate, root, &objects)?;
        Ok((gate, args, snapshot))
    })
    .await
    .map_err(joined)??;
    pre_commit(&gate, &tree.path, &task, &args, cancelled).await?;
    sealed()?;
    let committed = tokio::task::spawn_blocking(move || {
        eawf_git::worktree::verify_pointers(&tree, &main)?;
        // The hook's git is gone with its jail.
        eawf_git::worktree::clear_own_locks(&tree);
        let trailers = Trailers {
            batch: &batch,
            task: &task,
        };
        Ok::<_, CommitError>(eawf_git::commit::commit_snapshot(
            &tree.path,
            &tree.branch,
            &snapshot,
            &message,
            trailers,
        )?)
    })
    .await
    .map_err(joined)??;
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
/// store `objects` as `$1`. A hook git does not find passes, unless the hub
/// sees one, `installed`.
fn pre_commit_args(objects: &Path, installed: bool) -> [OsString; 5] {
    [
        "-c".into(),
        PRE_COMMIT.into(),
        "sh".into(),
        objects.as_os_str().to_owned(),
        if installed { "" } else { IGNORE_MISSING }.into(),
    ]
}

/// Writes the settings [`HANDED_ON`] and the hooks the configuration
/// defines, as the hub's git reads them in the worktree `root`, into the
/// global git configuration of the gate jail's home `home`. The hook's git
/// would skip a hook of the operator's own configuration without a word;
/// one whose program the jail does not show fails there instead.
///
/// # Errors
///
/// Returns [`CommitError::Git`] when git cannot be started or cannot read a
/// setting, or the file cannot be written.
#[cfg(target_os = "linux")]
fn hand_on_git_config(root: &Path, home: &Path) -> Result<(), CommitError> {
    let mut text = Vec::new();
    for (kind, name) in HANDED_ON {
        let args = ["config", "--null", kind, "--get", name];
        // git exits 1 for a setting that is not set.
        let Some(printed) = git(root, &args.map(OsStr::new), &[0, 1])? else {
            continue;
        };
        let value = printed.strip_suffix(b"\0").unwrap_or(&printed);
        set(&mut text, name.as_bytes(), value);
    }
    for Setting { name, value } in hook_settings(root)? {
        set(&mut text, &name, &value);
    }
    let file = home.join(".gitconfig");
    std::fs::write(&file, text).map_err(|error| {
        CommitError::Git(GitError::Spawn {
            detail: format!("cannot write {}: {error}", file.display()),
        })
    })
}

/// A setting as git prints it.
#[cfg(target_os = "linux")]
struct Setting {
    name: Vec<u8>,
    value: Vec<u8>,
}

/// Returns each `hook.*` setting git reads in the checkout `root`, in its
/// order; one with no value is a true one.
///
/// # Errors
///
/// Returns [`CommitError::Git`] when git fails.
#[cfg(target_os = "linux")]
fn hook_settings(root: &Path) -> Result<Vec<Setting>, CommitError> {
    let args = ["config", "--null", "--get-regexp", r"^hook\."];
    let printed = git(root, &args.map(OsStr::new), &[0, 1])?.unwrap_or_default();
    Ok(printed
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let mut parts = entry.splitn(2, |byte| *byte == b'\n');
            let name = parts.next().unwrap_or_default().to_vec();
            let value = parts.next().unwrap_or(b"true").to_vec();
            Setting { name, value }
        })
        .collect())
}

/// A pre-commit hook of a git configuration.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct ConfiguredHook {
    /// Whether it runs before a commit.
    pre_commit: bool,
    /// Whether it is turned off.
    off: bool,
    command: Vec<u8>,
}

/// Returns the pre-commit hooks that the git configuration of the checkout
/// `root` defines and does not turn off, each command with its hook's name.
/// git runs them since 2.54: the last command of a hook counts, and an empty
/// event takes back those before it.
///
/// # Errors
///
/// Returns [`CommitError::Git`] when git fails.
#[cfg(target_os = "linux")]
fn configured_hooks(root: &Path) -> Result<BTreeMap<Vec<u8>, String>, CommitError> {
    let mut hooks: BTreeMap<String, ConfiguredHook> = BTreeMap::new();
    for Setting { name, value } in hook_settings(root)? {
        let setting = String::from_utf8_lossy(&name);
        // A key such as `hook.jobs` names no hook.
        let Some((name, key)) = setting
            .strip_prefix("hook.")
            .and_then(|rest| rest.rsplit_once('.'))
        else {
            continue;
        };
        let hook = hooks.entry(name.to_owned()).or_default();
        match key {
            "event" => {
                hook.pre_commit = (hook.pre_commit && !value.is_empty()) || value == b"pre-commit"
            }
            "command" => hook.command = value,
            "enabled" => {
                let value = value.to_ascii_lowercase();
                hook.off = matches!(&value[..], b"" | b"0" | b"no" | b"off" | b"false");
            }
            _ => {}
        }
    }
    Ok(hooks
        .into_iter()
        .filter(|(_, hook)| hook.pre_commit && !hook.off)
        .map(|(name, hook)| (hook.command, name))
        .collect())
}

/// Adds the setting `name`, as git prints a name, with `value` to the git
/// configuration `text`. A value given to `git config` instead would stand
/// in the list of processes, which every user can read.
#[cfg(target_os = "linux")]
fn set(text: &mut Vec<u8>, name: &[u8], value: &[u8]) {
    let escaped = |bytes: &[u8]| {
        bytes.iter().fold(Vec::new(), |mut escaped, byte| {
            match byte {
                b'"' | b'\\' => escaped.extend([b'\\', *byte]),
                b'\n' => escaped.extend(b"\\n"),
                _ => escaped.push(*byte),
            }
            escaped
        })
    };
    // The parts between the first and the last dot are one name, dots and
    // spaces included.
    let mut ends = name.splitn(2, |byte| *byte == b'.');
    let section = ends.next().unwrap_or_default();
    let mut ends = ends
        .next()
        .unwrap_or_default()
        .rsplitn(2, |byte| *byte == b'.');
    let key = ends.next().unwrap_or_default();
    text.push(b'[');
    text.extend(section);
    if let Some(named) = ends.next() {
        text.extend(b" \"");
        text.extend(escaped(named));
        text.push(b'"');
    }
    text.extend(b"]\n\t");
    text.extend(key);
    text.extend(b" = \"");
    text.extend(escaped(value));
    text.extend(b"\"\n");
}

/// Returns whether the hub's git, in the worktree `root`, finds a
/// pre-commit hook it would run.
///
/// # Errors
///
/// Returns [`CommitError::Git`] when git cannot be started or does not name
/// its hook folder.
#[cfg(target_os = "linux")]
fn hook_installed(root: &Path) -> Result<bool, CommitError> {
    use std::os::unix::ffi::OsStringExt as _;

    // Printed relative to `root`: git makes no absolute path of one below a
    // file, as below `/dev/null`, which many set to have no hooks.
    let args = ["rev-parse", "--git-path", "hooks/pre-commit"];
    let mut printed = git(root, &args.map(OsStr::new), &[0])?.unwrap_or_default();
    printed.truncate(printed.trim_ascii_end().len());
    Ok(is_program(&root.join(OsString::from_vec(printed))))
}

/// Runs the hub's git with `args` in the worktree `root`, closed and
/// bounded as [`eawf_git::closed()`] says.
///
/// Returns what it printed, or `None` when it exited other than 0 with a
/// status in `passes`.
///
/// # Errors
///
/// Returns [`CommitError::Git`] when git cannot be started, does not end or
/// exits with a status not in `passes`.
#[cfg(target_os = "linux")]
fn git(root: &Path, args: &[&OsStr], passes: &[i32]) -> Result<Option<Vec<u8>>, CommitError> {
    let output = eawf_git::closed(root, args, eawf_git::CALL_LIMIT)?;
    let status = output.status.code();
    if !status.is_some_and(|code| passes.contains(&code)) {
        let command: Vec<_> = args.iter().map(|arg| arg.to_string_lossy()).collect();
        return Err(CommitError::Git(GitError::Failed {
            command: command.join(" "),
            status: status.map_or_else(|| "signal".to_owned(), |code| code.to_string()),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        }));
    }
    Ok((status == Some(0)).then_some(output.stdout))
}

/// Checks the pre-commit hook of the worktree `root` when git takes its
/// hooks from a folder of the worktree, which the Run writes: git skips a
/// hook that is gone or not executable without a word, so one HEAD has must
/// still be there, executable and not empty, and be what the commit holds.
/// A hook whose changed text the report lists runs as changed.
///
/// # Errors
///
/// Returns [`CommitError::HookDisabled`] or [`CommitError::HookUnreported`]
/// for a hook that fails the check, [`CommitError::HookNotConfigured`] when
/// the git configuration of the main checkout `main` defines one that the
/// worktree's does not, as [`check_hook_of_main`], and [`CommitError::Git`]
/// when git fails.
#[cfg(target_os = "linux")]
fn check_worktree_hook(main: &Path, root: &Path) -> Result<(), CommitError> {
    let of_worktree = hooks_path(root)?;
    check_hook_of_main(main, root, of_worktree.as_deref())?;
    let in_worktree = configured_hooks(root)?;
    for (command, name) in configured_hooks(main)? {
        if !in_worktree.contains_key(&command) {
            return Err(CommitError::HookNotConfigured { name });
        }
    }
    let Some(folder) = of_worktree else {
        return Ok(());
    };
    let hook = below(root, &folder.join("pre-commit"));
    let entry = match &hook {
        Some(hook) => committed_program(root, hook)?,
        None => None,
    };
    let (Some(hook), Some(entry)) = (hook, entry) else {
        return Ok(());
    };
    let file = root.join(&hook);
    if !is_program(&file) || !std::fs::metadata(&file).is_ok_and(|found| found.len() > 0) {
        return Err(CommitError::HookDisabled { hook });
    }
    // Through a link, the file it leads to is part of the hook as well.
    let mut parts = vec![entry];
    if let (Ok(root), Ok(target)) = (root.canonicalize(), file.canonicalize())
        && let Ok(target) = target.strip_prefix(root)
    {
        parts.push(target.to_path_buf());
    }
    if eawf_git::commit::differs_from_index(root, &parts)? {
        return Err(CommitError::HookUnreported { hook });
    }
    Ok(())
}

/// Checks that git runs the pre-commit hook of the main checkout `main`, if
/// it has one, in the worktree `root` too, whose `core.hooksPath` is
/// `of_worktree`: both take it from one folder outside the worktree, or from
/// the same place in each checkout, where HEAD has it or the worktree has it
/// alike.
///
/// # Errors
///
/// Returns [`CommitError::HookElsewhere`] when the folders differ, committed
/// hook or not, [`CommitError::HookOnlyInMain`] when the worktree does not
/// have the hook alike and [`CommitError::Git`] when git fails.
#[cfg(target_os = "linux")]
fn check_hook_of_main(
    main: &Path,
    root: &Path,
    of_worktree: Option<&Path>,
) -> Result<(), CommitError> {
    let shared = main.join(".git").join("hooks");
    let theirs = hooks_path(main)?.unwrap_or_else(|| shared.clone());
    let ours = of_worktree.unwrap_or(&shared);
    if !is_program(&main.join(&theirs).join("pre-commit")) {
        return Ok(());
    }
    if theirs.is_absolute() && theirs == ours {
        return Ok(());
    }
    // A link in the worktree is no proof, as it may lead elsewhere in the
    // gate jail.
    let place = below(root, ours);
    if place.is_none()
        && let (Ok(theirs), Ok(ours)) = (
            main.join(&theirs).canonicalize(),
            root.join(ours).canonicalize(),
        )
        && theirs == ours
    {
        return Ok(());
    }
    // Two spellings of one place are the same one.
    let folder = match (below(main, &theirs), place) {
        (Some(folder), Some(place)) if folder == place => folder,
        _ => {
            return Err(CommitError::HookElsewhere {
                hook: theirs.join("pre-commit"),
            });
        }
    };
    let hook = folder.join("pre-commit");
    if committed_program(root, &hook)?.is_none() && !has_same_hook(main, root, &folder)? {
        return Err(CommitError::HookOnlyInMain { hook });
    }
    Ok(())
}

/// Whether the worktree `root` has the pre-commit hook of the hook folder
/// `folder` of the main checkout `main`, where it is not committed: the same
/// program at the same place, through no link, and beside it the same of
/// every file git does not track there, as the hook may run one.
///
/// # Errors
///
/// Returns [`CommitError::Git`] when git fails.
#[cfg(target_os = "linux")]
fn has_same_hook(main: &Path, root: &Path, folder: &Path) -> Result<bool, CommitError> {
    let (theirs, ours) = (main.join(folder), root.join(folder));
    let is_plain = |file: &Path| {
        let resolved = root.canonicalize().map(|root| root.join(file));
        resolved.is_ok_and(|resolved| {
            root.join(file)
                .canonicalize()
                .is_ok_and(|found| found == resolved)
        })
    };
    let Some(folder) = below(root, folder) else {
        return Ok(false);
    };
    if !is_plain(&folder) {
        return Ok(false);
    }
    let Ok(entries) = std::fs::read_dir(&theirs) else {
        return Ok(false);
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let file = entry.path();
        if !std::fs::metadata(&file).is_ok_and(|found| found.is_file()) {
            continue;
        }
        let place = folder.join(&name);
        if name != "pre-commit" {
            let args = ["ls-tree", "-z", "HEAD", "--"].map(OsStr::new);
            let args = [&args[..], &[place.as_os_str()]].concat();
            if !git(root, &args, &[0])?.unwrap_or_default().is_empty() {
                continue;
            }
        }
        let own = ours.join(&name);
        // A FIFO would hold up the read.
        let same = is_plain(&place)
            && std::fs::metadata(&own).is_ok_and(|found| found.is_file())
            && is_program(&own) == is_program(&file)
            && matches!((std::fs::read(&own), std::fs::read(&file)), (Ok(own), Ok(file)) if own == file);
        if !same {
            return Ok(false);
        }
    }
    Ok(true)
}

/// Returns the folder git takes the hooks of the checkout `root` from, as
/// `core.hooksPath` names it: a relative one is in the checkout. `None` when
/// it is not set.
///
/// # Errors
///
/// Returns [`CommitError::Git`] when git fails.
#[cfg(target_os = "linux")]
fn hooks_path(root: &Path) -> Result<Option<PathBuf>, CommitError> {
    use std::os::unix::ffi::OsStringExt as _;

    let args = ["config", "--null", "--type=path", "--get", "core.hooksPath"];
    let printed = git(root, &args.map(OsStr::new), &[0, 1])?;
    Ok(printed.map(|mut folder| {
        folder.pop();
        PathBuf::from(OsString::from_vec(folder))
    }))
}

/// Whether git would run `file` as a hook.
#[cfg(target_os = "linux")]
fn is_program(file: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::metadata(file)
        .is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
}

/// Returns `path`, taken from the worktree `root` when it is relative, as a
/// path relative to `root` with no `.` or `..`; `None` when it leads out of
/// the worktree. No link below `root` is followed.
#[cfg(target_os = "linux")]
fn below(root: &Path, path: &Path) -> Option<PathBuf> {
    use std::path::Component;

    let resolved = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let path = if path.is_absolute() {
        path.strip_prefix(root)
            .or_else(|_| path.strip_prefix(&resolved))
            .ok()?
    } else {
        path
    };
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(name) => clean.push(name),
            Component::CurDir => {}
            Component::ParentDir => {
                if !clean.pop() {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    Some(clean)
}

/// Returns the entry by which the HEAD of the worktree `root` has `path` as
/// a program: `path` itself as an executable file, or the first link on the
/// way to it. `None` when HEAD has neither.
///
/// # Errors
///
/// Returns [`CommitError::Git`] when git fails.
#[cfg(target_os = "linux")]
fn committed_program(root: &Path, path: &Path) -> Result<Option<PathBuf>, CommitError> {
    let mut steps: Vec<&Path> = path
        .ancestors()
        .filter(|step| !step.as_os_str().is_empty())
        .collect();
    steps.reverse();
    for step in steps {
        let args = ["ls-tree", "-z", "HEAD", "--"].map(OsStr::new);
        let args = [&args[..], &[step.as_os_str()]].concat();
        let printed = git(root, &args, &[0])?.unwrap_or_default();
        if printed.starts_with(b"120000 ") || (step == path && printed.starts_with(b"100755 ")) {
            return Ok(Some(step.to_path_buf()));
        }
    }
    Ok(None)
}

/// Prepares `gate` for the pre-commit hook of the worktree `root`, with
/// `objects` the shared object store: the hook's git is to use the identity
/// and hook folder of the hub's. A hook the hub sees and the jail does not,
/// as in the operator's home, will refuse the commit.
///
/// Returns the arguments of `sh` for [`pre_commit`].
///
/// # Errors
///
/// As [`check_worktree_hook`], and [`CommitError::Git`] when the hub's git
/// configuration cannot be read or handed on.
#[cfg(target_os = "linux")]
fn prepare(gate: &GateJail, root: &Path, objects: &Path) -> Result<[OsString; 5], CommitError> {
    check_worktree_hook(&gate.jail.main_checkout, root)?;
    hand_on_git_config(root, &gate.jail.run_home)?;
    Ok(pre_commit_args(objects, hook_installed(root)?))
}

/// Returns the arguments of `sh` for [`pre_commit`], with `objects` the
/// shared object store.
///
/// # Errors
///
/// Never: off Linux the jail back end refuses the hook at its launch.
#[cfg(not(target_os = "linux"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the Linux function of this name can fail"
)]
fn prepare(_gate: &GateJail, _root: &Path, objects: &Path) -> Result<[OsString; 5], CommitError> {
    Ok(pre_commit_args(objects, false))
}

/// Runs the pre-commit hook of `task`'s worktree in `gate`, whose
/// workspace is that worktree, with the arguments [`prepare`] returned,
/// until it ends or `cancelled` gives a request.
///
/// # Errors
///
/// As [`settle`], and [`CommitError::Jail`] when the jail does not start.
#[cfg(target_os = "linux")]
async fn pre_commit(
    gate: &GateJail,
    _root: &Path,
    task: &TaskKey,
    args: &[OsString],
    cancelled: impl Future<Output = RequestStamp>,
) -> Result<(), CommitError> {
    let child = eawf_jail::launch(&gate.jail, &gate.hub, "sh".as_ref(), args, gate.confinement)?;
    settle(child, task, gate.limit, cancelled).await
}

/// Runs the pre-commit hook of `task`'s worktree `root` through this
/// host's jail launcher, with the arguments [`prepare`] returned.
///
/// # Errors
///
/// As [`settle`], and [`CommitError::Jail`] when the jail does not start,
/// which off Linux is every time until its back end launches commands.
#[cfg(not(target_os = "linux"))]
async fn pre_commit(
    gate: &GateJail,
    root: &Path,
    task: &TaskKey,
    args: &[OsString],
    cancelled: impl Future<Output = RequestStamp>,
) -> Result<(), CommitError> {
    let mut command = eawf_layout::process::command("sh");
    command.args(args).current_dir(root);
    let child = eawf_jail::launch(&command)?;
    settle(child, task, gate.limit, cancelled).await
}

/// A running hook, which its drop kills and reaps, so a hook nobody waits
/// for any more does not run on. The jail ends every process inside it with
/// its first one, and the scope goes with the last.
struct Hook(Child);

impl Drop for Hook {
    fn drop(&mut self) {
        // One that exited cannot be killed; the wait reaps it.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Waits for the hook `child` of `task` to end, its input closed, for at
/// most `limit` and until `cancelled` gives a request; it is stopped then.
///
/// # Errors
///
/// Returns [`CommitError::PreCommit`] when it exits other than 0,
/// [`CommitError::Hook`] when its output cannot be read,
/// [`CommitError::HookTimedOut`] at `limit` and [`CommitError::Cancelled`]
/// for a cancel, which goes first when both hold.
async fn settle(
    child: Child,
    task: &TaskKey,
    limit: Duration,
    cancelled: impl Future<Output = RequestStamp>,
) -> Result<(), CommitError> {
    let mut hook = Hook(child);
    drop(hook.0.stdin.take());
    let unread = |error: std::io::Error| CommitError::Hook(error.to_string());
    let ended = async {
        let mut output = Vec::new();
        if let Some(stdout) = hook.0.stdout.take() {
            let stdout = tokio::process::ChildStdout::from_std(stdout).map_err(unread)?;
            output = ends_of(stdout, OUTPUT_KEPT).await.map_err(unread)?;
        }
        loop {
            if let Some(status) = hook.0.try_wait().map_err(unread)? {
                return Ok::<_, CommitError>((status, output));
            }
            tokio::time::sleep(EXIT_POLL).await;
        }
    };
    let (status, output) = tokio::select! {
        biased;
        request = cancelled => return Err(CommitError::Cancelled { request }),
        ended = ended => ended?,
        () = tokio::time::sleep(limit) => {
            return Err(CommitError::HookTimedOut { task: task.clone(), limit });
        }
    };
    if status.success() {
        return Ok(());
    }
    Err(CommitError::PreCommit {
        task: task.clone(),
        status: status.code(),
        output: String::from_utf8_lossy(&output).into_owned(),
    })
}

/// Reads `output` to its end and returns its first and its last `kept`
/// bytes, with a line that says how many bytes between them were left out;
/// all of it when it is no longer than both.
///
/// # Errors
///
/// Returns the error of a read.
async fn ends_of(
    mut output: impl tokio::io::AsyncRead + Unpin,
    kept: usize,
) -> std::io::Result<Vec<u8>> {
    let mut text = Vec::new();
    (&mut output)
        .take(u64::try_from(kept).unwrap_or(u64::MAX))
        .read_to_end(&mut text)
        .await?;
    let mut tail = Vec::new();
    let mut left_out = 0;
    // Reading a further `kept` bytes at a time bounds what is held.
    loop {
        let more = (&mut output)
            .take(u64::try_from(kept).unwrap_or(u64::MAX))
            .read_to_end(&mut tail)
            .await?;
        if more == 0 {
            break;
        }
        let over = tail.len().saturating_sub(kept);
        tail.drain(..over);
        left_out += over;
    }
    if left_out > 0 {
        text.extend_from_slice(format!("\n[{left_out} bytes left out]\n").as_bytes());
    }
    text.append(&mut tail);
    Ok(text)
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
    use eawf_jail::credential::Credential;
    use eawf_jail::{Confinement, Limits, RunJail, Workspace};
    use eawf_model::keys::TaskKey;
    use eawf_model::rows::RepoPath;
    use eawf_store::record::{CommittedRef, RequestStamp};
    use tempfile::TempDir;

    use super::{CommitError, GateJail, HOOK_LIMIT, Reported, hook_installed};
    use crate::repo_state::RepoState;
    use crate::worker::supervise::tests::{Fixture, SUBSCRIPTION, TASK, TestResult, scenario};

    const RUN: &str = "RUN-00000001";

    /// [`super::commit_reported`] with no cancel and every refusal recorded.
    async fn commit_reported(
        state: &RepoState,
        reported: Reported,
        gate: GateJail,
    ) -> Result<CommittedRef, CommitError> {
        super::commit_reported(state, reported, gate, std::future::pending(), || Ok(())).await
    }

    /// Prepares and runs the hook with no cancel.
    async fn pre_commit(
        gate: &GateJail,
        root: &Path,
        task: &TaskKey,
        objects: &Path,
    ) -> Result<(), CommitError> {
        let args = super::prepare(gate, root, objects)?;
        super::pre_commit(gate, root, task, &args, std::future::pending()).await
    }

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
                    credential: Credential::None,
                    limits: Limits {
                        memory_max_bytes: 1 << 30,
                        tasks_max: 256,
                    },
                    scope,
                },
                hub,
                confinement,
                limit: HOOK_LIMIT,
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

        pre_commit(&committing.gate()?, root, &reported.task, &store).await?;

        assert_eq!(
            files(&store)?,
            before,
            "the shared object store is unchanged"
        );
        assert!(
            !files(&committing.folders.path().join("home").join("objects"))?.is_empty(),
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
        pre_commit(&unjailed, root, &reported.task, &store).await?;
        assert!(
            ran.is_file() && escape.is_file(),
            "unjailed, the hook escapes"
        );
        fs::remove_file(&ran)?;
        fs::remove_file(&escape)?;
        let before = files(&store)?;

        let jailed = committing.gate_confined(Confinement::Jail)?;
        let refused = pre_commit(&jailed, root, &reported.task, &store).await;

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
    async fn gate_jail_git_takes_the_identity_and_hook_folder_of_the_hubs_git() -> TestResult {
        let committing = Committing::new().await?;
        let hooks = committing.fixture.main.join(".git").join("hooks");
        committing.hook("#!/bin/sh\ngit config --global --list > \"$TMPDIR/global\"\n")?;
        let root = &committing.tree.path;
        let store = eawf_git::commit::object_dir(root)?;

        pre_commit(&committing.gate()?, root, &TASK.parse()?, &store).await?;

        assert_eq!(
            fs::read_to_string(committing.run_tmp().join("global"))?,
            format!(
                "user.name=eawf fixture\nuser.email=\ncore.hookspath={}\n",
                hooks.display()
            )
        );
        Ok(())
    }

    /// The text of a hook may hold any character, and one too long for an
    /// argument shows that it is given to no program as one.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_jail_git_takes_each_hook_setting_as_it_stands() -> TestResult {
        let committing = Committing::new().await?;
        let main = &committing.fixture.main;
        let odd = " a \"b\" \\c\\ #d ;e\n\tf\r ";
        git_in(main, &["config", r#"hook.a.b "c\d.command"#, odd])?;
        let long = "x".repeat(200_000);
        let config = main.join(".git/config");
        let mut text = fs::read_to_string(&config)?;
        text.push_str(&format!("[hook \"long\"]\n\tcommand = {long}\n\tenabled\n"));
        fs::write(&config, text)?;
        let home = tempfile::tempdir()?;

        super::hand_on_git_config(&committing.tree.path, home.path())?;

        let list = |file: &Path| -> Result<Vec<String>, Box<dyn Error>> {
            let file = file.to_string_lossy();
            let listed = git_in(main, &["config", "--file", &file, "--null", "--list"])?;
            let hooks = listed
                .split('\0')
                .filter(|entry| entry.starts_with("hook."));
            Ok(hooks.map(str::to_owned).collect())
        };
        let given = list(&home.path().join(".gitconfig"))?;
        let expected = [
            format!("hook.a.b \"c\\d.command\n{odd}"),
            format!("hook.long.command\n{long}"),
            "hook.long.enabled\ntrue".to_owned(),
        ];
        assert!(given == expected, "{} settings differ", given.len());
        Ok(())
    }

    /// Husky generates its hook folder in the checkout it is installed in
    /// and keeps it out of git.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hook_only_the_main_checkout_has_refuses_the_commit() -> TestResult {
        let committing = Committing::new().await?;
        let main = &committing.fixture.main;
        git_in(main, &["config", "core.hooksPath", ".husky/_"])?;
        let generated = main.join(".husky/_/pre-commit");
        Committing::program(&generated, "#!/bin/sh\nexit 1\n")?;
        let root = &committing.tree.path;
        fs::write(root.join("listed.txt"), "listed\n")?;
        let base = committing.git(&["rev-parse", "HEAD"])?;

        // The folder may be tracked, and only the hook generated.
        for folder in [false, true] {
            if folder {
                fs::create_dir_all(root.join(".husky/_"))?;
            }
            let refused = commit_reported(
                &committing.state,
                committing.reported(&["listed.txt"])?,
                committing.gate()?,
            )
            .await;

            let Err(error @ CommitError::HookOnlyInMain { .. }) = refused else {
                return Err(format!("not refused: {refused:?}").into());
            };
            assert_eq!(error.code(), "pre_commit_failed");
            assert!(error.to_string().contains(".husky/_/pre-commit"), "{error}");
            assert_eq!(committing.git(&["rev-parse", "HEAD"])?, base);
        }
        // The Run's own program in its place is not that hook either, nor is
        // the hook with another file beside it that it may run.
        Committing::program(&main.join(".husky/_/h"), "exit 0\n")?;
        let own = root.join(".husky/_/pre-commit");
        Committing::program(&own, "#!/bin/sh\nexit 0\n")?;
        let changes: [(&str, &str, u32); 5] = [
            ("pre-commit", "#!/bin/sh\nexit 0\n", 0o755),
            ("pre-commit", "#!/bin/sh\nexit 1\n", 0o644),
            ("h", "exit 1\n", 0o755),
            ("h", "exit 0\n", 0o644),
            ("h", "", 0o755),
        ];
        for (name, text, mode) in changes {
            // As the tool installs it, then changed.
            for file in ["pre-commit", "h"] {
                fs::copy(
                    main.join(".husky/_").join(file),
                    root.join(".husky/_").join(file),
                )?;
            }
            super::check_worktree_hook(main, root)?;
            let changed = root.join(".husky/_").join(name);
            fs::write(&changed, text)?;
            fs::set_permissions(&changed, fs::Permissions::from_mode(mode))?;
            let refused = super::check_worktree_hook(main, root);
            assert!(
                matches!(&refused, Err(CommitError::HookOnlyInMain { .. })),
                "{name} {text:?} {mode:o}: {refused:?}"
            );
        }
        // A folder outside behind a link may be another one in the gate jail.
        fs::remove_dir_all(root.join(".husky"))?;
        std::os::unix::fs::symlink(main.join(".husky"), root.join(".husky"))?;
        let refused = super::check_worktree_hook(main, root);
        assert!(refused.is_err(), "a link: {refused:?}");
        fs::remove_file(root.join(".husky"))?;
        fs::create_dir_all(root.join(".husky/_"))?;
        // With no hook in the main checkout either, there is none to run.
        fs::remove_file(&generated)?;
        fs::remove_dir_all(root.join(".husky"))?;
        commit_reported(
            &committing.state,
            committing.reported(&["listed.txt"])?,
            committing.gate()?,
        )
        .await?;
        Ok(())
    }

    /// As a git of the worker killed at the end of its command leaves them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_lock_the_workers_git_left_does_not_refuse_the_commit() -> TestResult {
        let committing = Committing::new().await?;
        let locks = ["index.lock", "HEAD.lock"].map(|name| committing.tree.git_dir.join(name));
        for lock in &locks {
            fs::write(lock, "")?;
        }
        // The hook's own git may leave one as well.
        committing.hook(&format!("#!/bin/sh\n: > '{}'\n", locks[1].display()))?;
        fs::write(committing.tree.path.join("listed.txt"), "listed\n")?;

        commit_reported(
            &committing.state,
            committing.reported(&["listed.txt"])?,
            committing.gate()?,
        )
        .await?;

        for lock in &locks {
            assert!(!lock.exists(), "{}", lock.display());
        }
        Ok(())
    }

    /// git runs a hook its configuration defines since 2.54; an older one
    /// has no `git hook list` and runs none, in the jail or out of it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gate_jail_git_gets_the_hooks_the_hubs_configuration_defines() -> TestResult {
        let committing = Committing::new().await?;
        let main = &committing.fixture.main;
        let root = &committing.tree.path;
        // As one from the operator's home, which the jail does not show.
        let operator = committing.folders.path().join("operator-config");
        fs::write(
            &operator,
            "[hook \"a.b\"]\n\tevent = pre-commit\n\tevent = pre-push\n\tcommand = \"echo ran >> $TMPDIR/ran; exit 3\"\n\tenabled = true\n",
        )?;
        let path = operator.to_string_lossy().into_owned();
        git_in(main, &["config", "include.path", &path])?;
        let store = eawf_git::commit::object_dir(root)?;
        let gate = committing.gate()?;

        let ended = pre_commit(&gate, root, &TASK.parse()?, &store).await;

        let handed_on = gate.jail.run_home.join(".gitconfig");
        let handed_on = handed_on.to_string_lossy().into_owned();
        assert_eq!(
            git_in(
                main,
                &["config", "--file", &handed_on, "--get-regexp", r"^hook\."]
            )?,
            "hook.a.b.event pre-commit\nhook.a.b.event pre-push\nhook.a.b.command echo ran >> $TMPDIR/ran; exit 3\nhook.a.b.enabled true\n"
        );
        if git_in(main, &["hook", "list", "pre-commit"]).is_ok() {
            assert!(
                matches!(
                    ended,
                    Err(CommitError::PreCommit {
                        status: Some(_),
                        ..
                    })
                ),
                "{ended:?}"
            );
            let ran = fs::read_to_string(committing.run_tmp().join("ran"))?;
            assert_eq!(ran, "ran\n", "once, though two files define it");
        } else {
            ended?;
        }
        Ok(())
    }

    /// A hook folder outside every folder the jail shows, as one in the
    /// operator's home is, refuses the commit instead of skipping the hook.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "needs /usr/bin/bwrap and the user's systemd"]
    async fn gate_jail_under_bwrap_refuses_a_hook_only_the_hub_sees() -> TestResult {
        let committing = Committing::new().await?;
        let hooks = committing.folders.path().join("operator").join("hooks");
        Committing::program(&hooks.join("pre-commit"), "#!/bin/sh\nexit 0\n")?;
        let path = hooks.to_string_lossy().into_owned();
        git_in(
            &committing.fixture.main,
            &["config", "core.hooksPath", &path],
        )?;
        let root = &committing.tree.path;
        let store = eawf_git::commit::object_dir(root)?;

        let gate = committing.gate_confined(Confinement::Jail)?;
        let refused = pre_commit(&gate, root, &TASK.parse()?, &store).await;

        let Err(CommitError::PreCommit { output, .. }) = refused else {
            return Err(format!("the hidden hook was not refused: {refused:?}").into());
        };
        assert!(output.contains("pre-commit"), "{output}");
        fs::remove_file(hooks.join("pre-commit"))?;
        let gate = committing.gate_confined(Confinement::Jail)?;
        pre_commit(&gate, root, &TASK.parse()?, &store).await?;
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

        let Err(CommitError::Worktree(WorktreeError::Redirected { file, .. })) = refused else {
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
            matches!(&again, Err(WorktreeError::Redirected { file, .. }) if *file == head),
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
        let Err(CommitError::Worktree(WorktreeError::Redirected { file, .. })) = refused else {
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

    /// A hook that says in `marker` that it runs, then waits until `marker`
    /// is gone.
    fn waiting_hook(marker: &Path) -> String {
        format!(
            "#!/bin/sh\n: > '{0}'\nwhile [ -e '{0}' ]; do sleep 0.02; done\n",
            marker.display()
        )
    }

    /// The worker plants, in its temporary folder, an object with clean text
    /// under the name of the blob the hub stages.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_hook_reads_the_staged_content_and_no_object_a_worker_planted() -> TestResult {
        let committing = Committing::new().await?;
        committing.hook("#!/bin/sh\ngit show :listed.txt\nexit 1\n")?;
        let root = &committing.tree.path;
        fs::write(root.join("listed.txt"), "secret\n")?;
        let gate = committing.gate()?;
        let decoy = committing.folders.path().join("decoy");
        fs::create_dir(&decoy)?;
        git_in(&decoy, &["init", "--quiet"])?;
        fs::write(decoy.join("clean"), "clean\n")?;
        let loose = |id: &str| PathBuf::from(&id[..2]).join(&id[2..]);
        let clean = git_in(&decoy, &["hash-object", "-w", "clean"])?;
        let secret = committing.git(&["hash-object", "listed.txt"])?;
        let planted = committing
            .run_tmp()
            .join("objects")
            .join(loose(secret.trim()));
        fs::create_dir_all(planted.parent().ok_or("no parent")?)?;
        fs::copy(
            decoy.join(".git").join("objects").join(loose(clean.trim())),
            planted,
        )?;

        let refused = commit_reported(
            &committing.state,
            committing.reported(&["listed.txt"])?,
            gate,
        )
        .await;

        let Err(CommitError::PreCommit { output, .. }) = refused else {
            return Err(format!("not refused by the hook: {refused:?}").into());
        };
        assert_eq!(output, "secret\n");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_commit_refuses_a_path_with_a_filter_program_and_does_not_run_it() -> TestResult {
        let committing = Committing::new().await?;
        let marker = committing.folders.path().join("filter-ran");
        let root = &committing.tree.path;
        Committing::program(
            &root.join("filter.sh"),
            &format!("#!/bin/sh\necho ran > '{}'\ncat\n", marker.display()),
        )?;
        git_in(
            &committing.fixture.main,
            &["config", "filter.mark.clean", "./filter.sh"],
        )?;
        fs::write(root.join(".gitattributes"), "*.held filter=mark\n")?;
        fs::write(root.join("new.held"), "new\n")?;

        let refused = commit_reported(
            &committing.state,
            committing.reported(&["new.held"])?,
            committing.gate()?,
        )
        .await;

        let Err(error) = refused else {
            return Err("a filtered path was committed".into());
        };
        assert_eq!(error.code(), "commit_filtered");
        let message = error.to_string();
        assert!(
            message.contains("new.held") && message.contains("mark"),
            "{message}"
        );
        assert!(!marker.exists(), "the filter ran in the hub");
        assert!(committing.batch_steps()?.is_empty());
        Ok(())
    }

    /// Else the commit would hold in plain text what HEAD holds encrypted.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hub_commit_refuses_a_path_whose_filter_the_worker_took_away() -> TestResult {
        let committing = Committing::new().await?;
        let root = &committing.tree.path;
        fs::write(root.join(".gitattributes"), "*.key filter=lock\n")?;
        committing.git(&["add", ".gitattributes"])?;
        committing.git(&["commit", "--quiet", "-m", "filter"])?;
        git_in(
            &committing.fixture.main,
            &["config", "filter.lock.clean", "cat"],
        )?;
        fs::write(root.join(".gitattributes"), "")?;
        committing.git(&["add", ".gitattributes"])?;
        fs::write(root.join("a.key"), "secret\n")?;

        let refused = commit_reported(
            &committing.state,
            committing.reported(&["a.key"])?,
            committing.gate()?,
        )
        .await;

        assert_eq!(
            refused.map_err(|error| error.code()),
            Err("commit_filtered")
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hook_past_its_time_limit_refuses_the_commit() -> TestResult {
        let committing = Committing::new().await?;
        let marker = committing.folders.path().join("hook-runs");
        committing.hook(&waiting_hook(&marker))?;
        let base = committing.git(&["rev-parse", "HEAD"])?;
        fs::write(committing.tree.path.join("listed.txt"), "listed\n")?;
        let mut gate = committing.gate()?;
        assert_eq!(gate.limit.as_secs(), 600);
        gate.limit = std::time::Duration::ZERO;

        let refused = commit_reported(
            &committing.state,
            committing.reported(&["listed.txt"])?,
            gate,
        )
        .await;

        assert!(
            matches!(refused, Err(CommitError::HookTimedOut { .. })),
            "{refused:?}"
        );
        assert_eq!(committing.git(&["rev-parse", "HEAD"])?, base);
        assert!(committing.batch_steps()?.is_empty());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_that_waits_already_stops_the_commit() -> TestResult {
        let committing = Committing::new().await?;
        let base = committing.git(&["rev-parse", "HEAD"])?;
        fs::write(committing.tree.path.join("listed.txt"), "listed\n")?;
        let request =
            RequestStamp::new("runtime.run.control.request", "c", &serde_json::json!({}))?;

        let refused = super::commit_reported(
            &committing.state,
            committing.reported(&["listed.txt"])?,
            committing.gate()?,
            std::future::ready(request.clone()),
            || Ok(()),
        )
        .await;

        assert!(
            matches!(&refused, Err(CommitError::Cancelled { request: stamp }) if *stamp == request),
            "{refused:?}"
        );
        assert_eq!(committing.git(&["rev-parse", "HEAD"])?, base);
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hook_installed_finds_only_an_executable_file() -> TestResult {
        let committing = Committing::new().await?;
        let root = &committing.tree.path;
        assert!(!hook_installed(root)?, "no hook");
        committing.hook("#!/bin/sh\n")?;
        assert!(hook_installed(root)?);
        let args = super::prepare(&committing.gate()?, root, Path::new("objects"))?;
        assert_eq!(args[4], "", "a hook the jail does not find refuses");
        let hook = committing.fixture.main.join(".git/hooks/pre-commit");
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o644))?;
        assert!(!hook_installed(root)?, "not executable");
        fs::remove_file(&hook)?;
        fs::create_dir(&hook)?;
        assert!(!hook_installed(root)?, "a folder");
        Ok(())
    }

    /// A Task worktree whose HEAD holds the hook `hooks/pre-commit`, which
    /// always refuses, with `core.hooksPath` naming its folder.
    async fn with_worktree_hook() -> Result<Committing, Box<dyn Error>> {
        let committing = Committing::new().await?;
        let root = &committing.tree.path;
        Committing::program(&root.join("hooks/pre-commit"), "#!/bin/sh\nexit 1\n")?;
        committing.git(&["add", "hooks"])?;
        committing.git(&["commit", "--quiet", "-m", "hook"])?;
        git_in(
            &committing.fixture.main,
            &["config", "core.hooksPath", "hooks"],
        )?;
        fs::write(root.join("listed.txt"), "listed\n")?;
        Ok(committing)
    }

    /// git reads `config.worktree` of the main checkout there alone.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hook_folder_only_the_main_checkout_is_told_of_refuses_the_commit() -> TestResult {
        let committing = Committing::new().await?;
        let main = &committing.fixture.main;
        git_in(main, &["config", "extensions.worktreeConfig", "true"])?;
        let outside = main.with_file_name("hooks-of-main");
        for folder in ["hooks".to_owned(), outside.display().to_string()] {
            git_in(main, &["config", "--worktree", "core.hooksPath", &folder])?;
            assert!(super::check_worktree_hook(main, &committing.tree.path).is_ok());
            Committing::program(
                &main.join(&folder).join("pre-commit"),
                "#!/bin/sh\nexit 1\n",
            )?;

            let refused = super::check_worktree_hook(main, &committing.tree.path);

            assert!(
                matches!(&refused, Err(CommitError::HookElsewhere { .. })),
                "{folder}: {refused:?}"
            );
        }
        Ok(())
    }

    /// The worktree has the hook, committed or with the same text, but git
    /// does not look for it there.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hook_the_worktree_has_where_git_does_not_look_refuses_the_commit() -> TestResult {
        for (of_worktree, tracked) in [(None, true), (Some("other"), true), (Some("other"), false)]
        {
            let committing = Committing::new().await?;
            let (main, root) = (&committing.fixture.main, &committing.tree.path);
            for checkout in [main, root] {
                Committing::program(&checkout.join("hk/pre-commit"), "#!/bin/sh\nexit 1\n")?;
            }
            if tracked {
                committing.git(&["add", "hk"])?;
                committing.git(&["commit", "--quiet", "-m", "hook"])?;
            }
            git_in(main, &["config", "extensions.worktreeConfig", "true"])?;
            git_in(main, &["config", "--worktree", "core.hooksPath", "hk"])?;
            if let Some(folder) = of_worktree {
                git_in(main, &["config", "--local", "core.hooksPath", folder])?;
            }
            fs::write(root.join("listed.txt"), "listed\n")?;
            let base = committing.git(&["rev-parse", "HEAD"])?;

            let refused = commit_reported(
                &committing.state,
                committing.reported(&["listed.txt"])?,
                committing.gate()?,
            )
            .await;

            let case = format!("{of_worktree:?}, tracked {tracked}");
            let Err(error @ CommitError::HookElsewhere { .. }) = refused else {
                return Err(format!("{case}: not refused: {refused:?}").into());
            };
            assert_eq!(error.code(), "pre_commit_failed", "{case}");
            assert!(error.to_string().contains("git config --local"), "{error}");
            assert_eq!(committing.git(&["rev-parse", "HEAD"])?, base, "{case}");
        }
        Ok(())
    }

    /// By the configuration alone, as only git 2.54 and later runs them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_configured_hook_only_the_main_checkout_has_refuses_the_commit() -> TestResult {
        type Settings = &'static [(&'static str, &'static str)];

        const LINT: [(&str, &str); 2] = [("a.event", "pre-commit"), ("a.command", "lint")];
        // The settings of the shared configuration, then those of
        // `config.worktree` in the main checkout.
        let cases: [(Settings, Settings, bool); 11] = [
            (&[], &LINT, false),
            (&LINT, &[], true),
            (&LINT, &LINT, true),
            (&LINT, &[("a.command", "lint --all")], false),
            (&LINT, &[("a.enabled", "false")], true),
            (&LINT, &[("a.event", ""), ("a.command", "x")], true),
            (
                &LINT,
                &[("b.event", "pre-commit"), ("b.command", "lint")],
                true,
            ),
            (
                &[LINT[0], LINT[1], ("a.enabled", "no")],
                &[("a.enabled", "true")],
                false,
            ),
            (&[], &[LINT[0], ("a.event", "pre-push"), LINT[1]], false),
            (&[], &[("a.event", "pre-push"), LINT[1]], true),
            (&[], &[("jobs", "2")], true),
        ];
        for (shared, of_main, passes) in cases {
            let committing = Committing::new().await?;
            let main = &committing.fixture.main;
            git_in(main, &["config", "extensions.worktreeConfig", "true"])?;
            for (scope, settings) in [("--local", shared), ("--worktree", of_main)] {
                for (name, value) in settings {
                    let name = format!("hook.{name}");
                    git_in(main, &["config", scope, "--add", &name, value])?;
                }
            }

            let checked = super::check_worktree_hook(main, &committing.tree.path);

            let case = format!("{shared:?}, {of_main:?}: {checked:?}");
            if passes {
                assert!(checked.is_ok(), "{case}");
                continue;
            }
            let Err(error @ CommitError::HookNotConfigured { .. }) = checked else {
                return Err(case.into());
            };
            assert_eq!(error.code(), "pre_commit_failed");
            assert!(error.to_string().contains("pre-commit hook a,"), "{error}");
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hook_folder_of_dev_null_is_no_hook() -> TestResult {
        for scope in ["--local", "--worktree"] {
            let committing = Committing::new().await?;
            committing.hook("#!/bin/sh\nexit 1\n")?;
            let (main, root) = (&committing.fixture.main, &committing.tree.path);
            git_in(main, &["config", "extensions.worktreeConfig", "true"])?;
            // The host's own configuration may name a folder.
            git_in(main, &["config", "core.hooksPath", "none"])?;
            git_in(main, &["config", scope, "core.hooksPath", "/dev/null"])?;
            fs::write(root.join("listed.txt"), "listed\n")?;

            commit_reported(
                &committing.state,
                committing.reported(&["listed.txt"])?,
                committing.gate()?,
            )
            .await
            .map_err(|error| format!("{scope}: {error}"))?;
        }
        let committing = with_worktree_hook().await?;
        let (main, root) = (&committing.fixture.main, &committing.tree.path);
        Committing::program(&main.join("hooks/pre-commit"), "#!/bin/sh\n")?;
        git_in(main, &["config", "extensions.worktreeConfig", "true"])?;
        git_in(main, &["config", "--worktree", "core.hooksPath", "hooks"])?;
        git_in(main, &["config", "core.hooksPath", "/dev/null"])?;
        let refused = super::check_worktree_hook(main, root);
        assert!(
            matches!(&refused, Err(CommitError::HookElsewhere { .. })),
            "only the worktree has none: {refused:?}"
        );
        Ok(())
    }

    /// The Task's branch is older than the hook.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_hook_of_a_later_commit_is_not_said_to_be_untracked() -> TestResult {
        let committing = Committing::new().await?;
        let main = &committing.fixture.main;
        git_in(main, &["config", "core.hooksPath", "hooks"])?;
        Committing::program(&main.join("hooks/pre-commit"), "#!/bin/sh\n")?;
        git_in(main, &["add", "hooks"])?;
        git_in(main, &["commit", "--quiet", "-m", "hook"])?;

        let refused = super::check_worktree_hook(main, &committing.tree.path);

        let Err(error @ CommitError::HookOnlyInMain { .. }) = refused else {
            return Err(format!("not refused: {refused:?}").into());
        };
        let text = error.to_string();
        assert!(!text.contains("git does not track"), "{text}");
        assert!(
            text.contains("the Task's last commit does not have"),
            "{text}"
        );
        Ok(())
    }

    /// Each pair names one folder: the same place in both checkouts, or one
    /// folder for both.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn two_spellings_of_one_hook_folder_are_no_difference() -> TestResult {
        let committing = with_worktree_hook().await?;
        let (main, root) = (&committing.fixture.main, &committing.tree.path);
        Committing::program(&main.join("hooks/pre-commit"), "#!/bin/sh\nexit 1\n")?;
        Committing::program(&main.join(".git/hooks/pre-commit"), "#!/bin/sh\nexit 1\n")?;
        let outside = main.with_file_name("outside");
        Committing::program(&outside.join("pre-commit"), "#!/bin/sh\nexit 1\n")?;
        let link = main.with_file_name("link");
        std::os::unix::fs::symlink(&outside, &link)?;
        git_in(main, &["config", "extensions.worktreeConfig", "true"])?;
        let text = |path: &Path| path.display().to_string();
        let own = text(&main.join("hooks"));
        let git_hooks = text(&main.join(".git/hooks"));
        for (shared, of_main) in [
            (Some("hooks"), None),
            (Some("hooks"), Some("./hooks/")),
            (Some("hooks"), Some("x/../hooks")),
            (Some("hooks"), Some(&own)),
            (Some(&own), Some("hooks")),
            (Some(&own), None),
            (Some(&text(&outside)), Some(&text(&link))),
            (Some(&text(&link)), None),
            (Some(&git_hooks), Some(".git/hooks")),
            (None, None),
        ] {
            for (scope, value) in [("--local", shared), ("--worktree", of_main)] {
                // git exits 5 for one that is not set.
                let _ = git_in(main, &["config", scope, "--unset", "core.hooksPath"]);
                if let Some(value) = value {
                    git_in(main, &["config", scope, "core.hooksPath", value])?;
                }
            }

            let checked = super::check_worktree_hook(main, root);

            assert!(checked.is_ok(), "{shared:?}, {of_main:?}: {checked:?}");
        }
        // Given and not read, as the host's own configuration may name one.
        git_in(
            main,
            &["config", "--worktree", "core.hooksPath", &git_hooks],
        )?;
        super::check_hook_of_main(main, root, None)?;
        Ok(())
    }

    /// Only what git does not track there has to be the same: a tracked file
    /// may be another version in each checkout.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_tracked_file_beside_an_untracked_hook_may_differ() -> TestResult {
        let committing = Committing::new().await?;
        let (main, root) = (&committing.fixture.main, &committing.tree.path);
        git_in(main, &["config", "core.hooksPath", "hooks"])?;
        for (checkout, helper) in [(main, "of main\n"), (root, "of the Task\n")] {
            Committing::program(&checkout.join("hooks/pre-commit"), "#!/bin/sh\n")?;
            fs::write(checkout.join("hooks/helper"), helper)?;
        }
        let refused = super::check_worktree_hook(main, root);
        assert!(
            matches!(&refused, Err(CommitError::HookOnlyInMain { .. })),
            "untracked: {refused:?}"
        );

        committing.git(&["add", "hooks/helper"])?;
        committing.git(&["commit", "--quiet", "-m", "helper"])?;

        super::check_worktree_hook(main, root)?;
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worktree_hook_the_worker_put_out_of_use_refuses_the_commit() -> TestResult {
        type Disable = fn(&Path) -> std::io::Result<()>;
        let ways: [(&str, Disable); 3] = [
            ("not executable", |hook| {
                fs::set_permissions(hook, fs::Permissions::from_mode(0o644))
            }),
            ("deleted", |hook| fs::remove_file(hook)),
            ("emptied", |hook| fs::write(hook, "")),
        ];
        for (way, disable) in ways {
            for listed in [&["listed.txt"][..], &["listed.txt", "hooks/pre-commit"]] {
                let committing = with_worktree_hook().await?;
                disable(&committing.tree.path.join("hooks/pre-commit"))?;

                let refused = commit_reported(
                    &committing.state,
                    committing.reported(listed)?,
                    committing.gate()?,
                )
                .await;

                assert!(
                    matches!(&refused, Err(CommitError::HookDisabled { hook }) if hook == Path::new("hooks/pre-commit")),
                    "{way}, {listed:?}: {refused:?}"
                );
            }
        }
        Ok(())
    }

    /// A changed hook runs as changed only when the commit holds the change.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worktree_hook_with_changed_text_runs_only_when_reported() -> TestResult {
        let committing = with_worktree_hook().await?;
        let hook = committing.tree.path.join("hooks/pre-commit");
        let commit = |paths: &[&str]| -> Result<_, Box<dyn Error>> {
            Ok(commit_reported(
                &committing.state,
                committing.reported(paths)?,
                committing.gate()?,
            ))
        };
        let unchanged = commit(&["listed.txt"])?.await;
        assert!(
            matches!(unchanged, Err(CommitError::PreCommit { .. })),
            "{unchanged:?}"
        );
        fs::write(&hook, "#!/bin/sh\nexit 0\n")?;

        let unreported = commit(&["listed.txt"])?.await;
        assert!(
            matches!(unreported, Err(CommitError::HookUnreported { .. })),
            "{unreported:?}"
        );

        commit(&["listed.txt", "hooks/pre-commit"])?.await?;
        assert_eq!(
            committing.git(&["show", "--name-only", "--format=", "HEAD"])?,
            "hooks/pre-commit\nlisted.txt\n"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worktree_hook_behind_a_link_is_checked_with_its_target() -> TestResult {
        let committing = with_worktree_hook().await?;
        let root = &committing.tree.path;
        std::os::unix::fs::symlink("hooks", root.join("linked"))?;
        committing.git(&["add", "linked"])?;
        committing.git(&["commit", "--quiet", "-m", "link"])?;
        let folder = root.join("linked").to_string_lossy().into_owned();
        git_in(
            &committing.fixture.main,
            &["config", "core.hooksPath", &folder],
        )?;
        let commit = || -> Result<_, Box<dyn Error>> {
            Ok(commit_reported(
                &committing.state,
                committing.reported(&["listed.txt"])?,
                committing.gate()?,
            ))
        };
        fs::write(root.join("hooks/pre-commit"), "#!/bin/sh\nexit 0\n")?;
        let target = commit()?.await;
        assert!(
            matches!(target, Err(CommitError::HookUnreported { .. })),
            "{target:?}"
        );
        Committing::program(&root.join("other/pre-commit"), "#!/bin/sh\nexit 0\n")?;
        fs::remove_file(root.join("linked"))?;
        std::os::unix::fs::symlink("other", root.join("linked"))?;
        let link = commit()?.await;
        assert!(
            matches!(link, Err(CommitError::HookUnreported { .. })),
            "{link:?}"
        );
        Ok(())
    }

    #[tokio::test]
    async fn the_middle_of_a_long_hook_output_is_left_out() -> TestResult {
        for (output, kept) in [
            ("", ""),
            ("abc", "abc"),
            ("abcdef", "abcdef"),
            ("abcXdef", "abc\n[1 bytes left out]\ndef"),
            ("abc-0123456789-def", "abc\n[12 bytes left out]\ndef"),
        ] {
            let text = super::ends_of(output.as_bytes(), 3).await?;
            assert_eq!(String::from_utf8(text)?, kept, "{output}");
        }
        Ok(())
    }

    #[test]
    fn a_git_call_that_does_not_end_refuses_the_commit() {
        let error = CommitError::from(eawf_git::GitError::TimedOut {
            command: "add".to_owned(),
            seconds: 60,
            gone: true,
        });
        assert_eq!(error.code(), "commit_refused");
    }

    #[test]
    fn below_takes_paths_inside_the_worktree_only() {
        let root = Path::new("/root/tree");
        let cases = [
            ("hooks/pre-commit", Some("hooks/pre-commit")),
            ("./a/../hooks/pre-commit", Some("hooks/pre-commit")),
            ("/root/tree/hooks/pre-commit", Some("hooks/pre-commit")),
            ("../other/pre-commit", None),
            ("/root/trees/pre-commit", None),
        ];
        for (path, expected) in cases {
            assert_eq!(
                super::below(root, Path::new(path)).as_deref(),
                expected.map(Path::new),
                "{path}"
            );
        }
    }
}
