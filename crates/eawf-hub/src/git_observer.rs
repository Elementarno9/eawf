//! The ref snapshot of one repository, recomputed on a file-watch change
//! and on a read that finds it old.
//!
//! A check runs `git for-each-ref` once and reads the `HEAD` file of the
//! main checkout and of every linked worktree, then hashes both into a
//! digest; two snapshots with equal digests name the same refs and heads.
//! Correctness never depends on a trigger, because a read that depends on
//! git facts asks [`GitObserver::fresh`], which re-checks a snapshot older
//! than [`MAX_AGE`]. The hub's file watch on git's common directory
//! (`HEAD`, `packed-refs`, `refs/` and every directory below it,
//! `worktrees/*/HEAD`), debounced by [`DEBOUNCE`], keeps the snapshot
//! fresh ahead of reads where a watch runs.
//!
//! The observer only reads: it installs no git hook and fetches nothing.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::process::Command;
use tokio::sync::{Mutex, Semaphore, mpsc};
use tokio::task::JoinHandle;

use crate::watcher::{FileWatch, Names, Subscription};

/// How long a file-watch wake waits for further changes before the check,
/// so that one git command touching several refs costs one check.
pub const DEBOUNCE: Duration = Duration::from_millis(200);

/// The oldest snapshot a read that depends on git facts accepts.
pub const MAX_AGE: Duration = Duration::from_secs(2);

/// The most git commands the hub runs at once; size the semaphore given
/// to [`GitObserver::start`] with it. An observer runs one check at a time,
/// well inside the bound of four per repository.
pub const GIT_CALLS_PER_HUB: usize = 8;

/// The `for-each-ref` format: object id, one space, full ref name.
const REF_FORMAT: &str = "--format=%(objectname) %(refname)";

/// The entries of git's common directory that move a ref or a head, and
/// the two directories whose creation adds watches.
const COMMON_DIR_NAMES: Names = Names::Only(&["HEAD", "packed-refs", "refs", "worktrees"]);

/// The entry of a linked worktree's git directory that moves its head.
const WORKTREE_NAMES: Names = Names::Only(&["HEAD"]);

/// One ref as `git for-each-ref` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRef {
    /// The full ref name, such as `refs/heads/main` or `refs/tags/v1.0`.
    pub name: String,
    /// The object id the ref points at, in hex.
    pub id: String,
}

/// What a `HEAD` file holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Head {
    /// A branch, by full ref name; it may not exist yet (an unborn branch).
    Symbolic(String),
    /// A detached head, by object id in hex.
    Detached(String),
}

/// The head of one checkout of the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeHead {
    /// The linked worktree's name under `<common dir>/worktrees/`, or
    /// `None` for the main checkout.
    pub worktree: Option<String>,
    /// Its head.
    pub head: Head,
}

/// The refs and heads of one repository at one check.
#[derive(Debug, Clone)]
pub struct RefSnapshot {
    /// Every ref, in git's order (by name).
    pub refs: Vec<GitRef>,
    /// The main checkout's head first, then the linked worktrees' by name.
    pub heads: Vec<WorktreeHead>,
    /// A hash of `refs` and `heads`, stable across processes and builds:
    /// the snapshot changed exactly when its digest did, barring a 64-bit
    /// collision.
    pub digest: u64,
    /// When the check finished.
    pub checked_at: Instant,
}

impl RefSnapshot {
    fn new(refs: Vec<GitRef>, heads: Vec<WorktreeHead>) -> Self {
        let mut hash = Fnv1a::default();
        for git_ref in &refs {
            hash.write(git_ref.id.as_bytes());
            hash.write(b" ");
            hash.write(git_ref.name.as_bytes());
            hash.write(b"\n");
        }
        for head in &heads {
            hash.write(b"HEAD ");
            hash.write(head.worktree.as_deref().unwrap_or_default().as_bytes());
            match &head.head {
                Head::Symbolic(name) => {
                    hash.write(b" ref: ");
                    hash.write(name.as_bytes());
                }
                Head::Detached(id) => {
                    hash.write(b" ");
                    hash.write(id.as_bytes());
                }
            }
            hash.write(b"\n");
        }
        Self {
            refs,
            heads,
            digest: hash.0,
            checked_at: Instant::now(),
        }
    }
}

/// 64-bit FNV-1a: a fixed function, so a digest can key a cache that
/// outlives the hub process.
struct Fnv1a(u64);

impl Default for Fnv1a {
    fn default() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }
}

impl Fnv1a {
    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
}

/// Why a check could not produce a snapshot.
#[derive(Debug, thiserror::Error)]
pub enum CheckError {
    /// git could not be started.
    #[error("cannot run git: {0}")]
    Spawn(#[source] io::Error),
    /// git exited with a failure.
    #[error("git {command} failed: {detail}")]
    Git {
        /// The git subcommand.
        command: &'static str,
        /// The exit status and git's message.
        detail: String,
    },
    /// git printed a line that is not what the subcommand prints.
    #[error("git {command} printed {line:?}")]
    Output {
        /// The git subcommand.
        command: &'static str,
        /// The line, lossily decoded.
        line: String,
    },
    /// A `HEAD` file or the worktrees folder could not be read.
    #[error("cannot read {}: {source}", path.display())]
    Read {
        /// The file or folder.
        path: PathBuf,
        /// The system's error.
        source: io::Error,
    },
}

/// The git observer of one repository. Dropping it stops its watch.
#[derive(Debug)]
pub struct GitObserver {
    inner: Arc<Inner>,
    /// The task following the file watch; `None` without a watch.
    follower: Option<JoinHandle<()>>,
}

#[derive(Debug)]
struct Inner {
    common_dir: PathBuf,
    git: Arc<Semaphore>,
    /// The latest snapshot. A check holds the lock until it has replaced
    /// it, so concurrent triggers share one git command.
    latest: Mutex<Arc<RefSnapshot>>,
}

impl GitObserver {
    /// Finds the git common directory of the main checkout `main_root`,
    /// subscribes it to `watch` when given, takes the first snapshot and
    /// starts the task following the watch on the current Tokio runtime.
    ///
    /// `watch` is the hub's file watch, or `None` where none runs: then
    /// freshness rests on [`GitObserver::fresh`]. `git` bounds the git commands of the whole hub; give every
    /// observer the same semaphore of [`GIT_CALLS_PER_HUB`] permits.
    ///
    /// # Errors
    ///
    /// Returns [`CheckError`] when `main_root` is in no git repository or
    /// the first check fails.
    pub async fn start(
        main_root: &Path,
        watch: Option<&FileWatch>,
        git: Arc<Semaphore>,
    ) -> Result<Self, CheckError> {
        let command = "rev-parse";
        let mut rev_parse = Command::from(eawf_layout::process::command("git"));
        rev_parse.arg("-C").arg(main_root).args([
            command,
            "--path-format=absolute",
            "--git-common-dir",
        ]);
        let common_dir = PathBuf::from(run_git(&git, command, rev_parse).await?.trim_end());
        // The watch is armed before the first check, so no change falls
        // between the two.
        let followed = match watch {
            Some(watch) => {
                let (subscription, woken) = watch.subscribe();
                if let Some(dirs) = watched_dirs(&common_dir).await {
                    subscription.set_dirs(dirs);
                }
                Some((subscription, woken))
            }
            None => None,
        };
        let first = check(&common_dir, &git).await?;
        let inner = Arc::new(Inner {
            common_dir,
            git,
            latest: Mutex::new(Arc::new(first)),
        });
        let follower = followed.map(|(subscription, woken)| {
            tokio::spawn(follow(Arc::clone(&inner), subscription, woken))
        });
        Ok(Self { inner, follower })
    }

    /// Returns a snapshot at most [`MAX_AGE`] old, checking again first
    /// when the latest is older. Every read that depends on git facts
    /// goes through here.
    ///
    /// # Errors
    ///
    /// Returns [`CheckError`] when a needed check fails.
    pub async fn fresh(&self) -> Result<Arc<RefSnapshot>, CheckError> {
        self.inner.refresh(MAX_AGE).await
    }
}

impl Drop for GitObserver {
    fn drop(&mut self) {
        if let Some(follower) = &self.follower {
            follower.abort();
        }
    }
}

impl Inner {
    /// Checks unless the latest snapshot is younger than `older_than`,
    /// and keeps the result as the latest.
    async fn refresh(&self, older_than: Duration) -> Result<Arc<RefSnapshot>, CheckError> {
        let mut latest = self.latest.lock().await;
        if latest.checked_at.elapsed() < older_than {
            return Ok(Arc::clone(&latest));
        }
        let next = Arc::new(check(&self.common_dir, &self.git).await?);
        *latest = Arc::clone(&next);
        Ok(next)
    }

    /// Checks for the file watch, which has no caller to answer.
    async fn refresh_logged(&self) {
        if let Err(error) = self.refresh(Duration::ZERO).await {
            tracing::warn!(common_dir = %self.common_dir.display(), %error, "ref snapshot check failed");
        }
    }
}

/// Follows the file watch: on a wake, waits [`DEBOUNCE`], swallows the
/// wakes that came meanwhile, re-reads the directories to watch and
/// checks.
async fn follow(inner: Arc<Inner>, subscription: Subscription, mut woken: mpsc::Receiver<()>) {
    while woken.recv().await.is_some() {
        tokio::time::sleep(DEBOUNCE).await;
        while woken.try_recv().is_ok() {}
        if let Some(dirs) = watched_dirs(&inner.common_dir).await {
            subscription.set_dirs(dirs);
        }
        inner.refresh_logged().await;
    }
}

/// Takes one snapshot: `git for-each-ref`, then every `HEAD` file.
async fn check(common_dir: &Path, git: &Semaphore) -> Result<RefSnapshot, CheckError> {
    let command = "for-each-ref";
    let mut for_each_ref = Command::from(eawf_layout::process::command("git"));
    for_each_ref
        .arg("--git-dir")
        .arg(common_dir)
        .args([command, REF_FORMAT]);
    let listed = run_git(git, command, for_each_ref).await?;
    let refs = listed
        .lines()
        .map(|line| match line.split_once(' ') {
            Some((id, name)) => Ok(GitRef {
                name: name.to_owned(),
                id: id.to_owned(),
            }),
            None => Err(CheckError::Output {
                command,
                line: line.to_owned(),
            }),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(RefSnapshot::new(refs, read_heads(common_dir).await?))
}

/// Runs `git` within the hub's bound and returns its standard output.
async fn run_git(
    git: &Semaphore,
    command: &'static str,
    mut git_command: Command,
) -> Result<String, CheckError> {
    // The hub never closes the semaphore; a closed one would only lift
    // the bound.
    let _slot = git.acquire().await.ok();
    let output = git_command
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .map_err(CheckError::Spawn)?;
    if !output.status.success() {
        return Err(CheckError::Git {
            command,
            detail: format!(
                "{}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        });
    }
    String::from_utf8(output.stdout).map_err(|error| CheckError::Output {
        command,
        line: String::from_utf8_lossy(error.as_bytes()).into_owned(),
    })
}

/// Reads the main checkout's `HEAD`, then each linked worktree's, sorted
/// by worktree name. A worktree folder without a `HEAD`, one being added
/// or removed, is left out, and so is one whose `HEAD` is no text file of at
/// most [`HEAD_BYTES`].
async fn read_heads(common_dir: &Path) -> Result<Vec<WorktreeHead>, CheckError> {
    let main = common_dir.join("HEAD");
    let head = read_head(&main).await?.ok_or_else(|| CheckError::Read {
        path: main,
        source: io::ErrorKind::NotFound.into(),
    })?;
    let mut heads = vec![WorktreeHead {
        worktree: None,
        head,
    }];
    let folder = common_dir.join("worktrees");
    let unreadable = |source| CheckError::Read {
        path: folder.clone(),
        source,
    };
    let mut entries = match tokio::fs::read_dir(&folder).await {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(heads),
        Err(error) => return Err(unreadable(error)),
    };
    let mut linked = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(unreadable)? {
        match read_head(&entry.path().join("HEAD")).await {
            Ok(Some(head)) => linked.push(WorktreeHead {
                worktree: Some(entry.file_name().to_string_lossy().into_owned()),
                head,
            }),
            Ok(None) => {}
            // A Run can write its worktree's HEAD, and what it writes there
            // must not cost the repository its git facts.
            Err(CheckError::Read { path, source })
                if matches!(
                    source.kind(),
                    io::ErrorKind::InvalidInput | io::ErrorKind::InvalidData
                ) =>
            {
                tracing::debug!(path = %path.display(), error = %source, "a worktree's HEAD is left out");
            }
            Err(error) => return Err(error),
        }
    }
    linked.sort_by(|a, b| a.worktree.cmp(&b.worktree));
    heads.extend(linked);
    Ok(heads)
}

/// The most bytes a `HEAD` file holds: a ref name with room to spare.
const HEAD_BYTES: u64 = 64 << 10;

/// Reads one `HEAD` file, following no link and waiting on no FIFO; `None`
/// when it, or its folder, is absent.
async fn read_head(path: &Path) -> Result<Option<Head>, CheckError> {
    let file = path.to_path_buf();
    let read = tokio::task::spawn_blocking(move || {
        let bytes = eawf_platform::read::regular_file(&file, HEAD_BYTES)?;
        String::from_utf8(bytes).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    });
    match read
        .await
        .unwrap_or_else(|error| Err(io::Error::other(error)))
    {
        Ok(text) => {
            let text = text.trim_end();
            Ok(Some(match text.strip_prefix("ref: ") {
                Some(name) => Head::Symbolic(name.to_owned()),
                None => Head::Detached(text.to_owned()),
            }))
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(source) => Err(CheckError::Read {
            path: path.to_path_buf(),
            source,
        }),
    }
}

/// Lists the directories to watch on the blocking pool; `None` when the
/// listing did not finish, so the caller keeps its current watches.
async fn watched_dirs(common_dir: &Path) -> Option<Vec<(PathBuf, Names)>> {
    let common_dir = common_dir.to_path_buf();
    match tokio::task::spawn_blocking(move || dirs_to_watch(&common_dir)).await {
        Ok(dirs) => Some(dirs),
        Err(error) => {
            tracing::warn!(%error, "watch directories not listed");
            None
        }
    }
}

/// The common directory, `refs/` and every directory below it, and
/// `worktrees/` with each linked worktree's folder. A directory that
/// cannot be listed is left out: a missing one is watched from its parent,
/// and a read's re-check covers the rest.
fn dirs_to_watch(common_dir: &Path) -> Vec<(PathBuf, Names)> {
    let mut dirs = vec![(common_dir.to_path_buf(), COMMON_DIR_NAMES)];
    let mut pending = vec![common_dir.join("refs")];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                pending.push(entry.path());
            }
        }
        dirs.push((dir, Names::Any));
    }
    let worktrees = common_dir.join("worktrees");
    if let Ok(entries) = fs::read_dir(&worktrees) {
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                dirs.push((entry.path(), WORKTREE_NAMES));
            }
        }
        dirs.push((worktrees, Names::Any));
    }
    dirs
}

#[cfg(all(test, unix))]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::Path;
    use std::time::Duration;

    use super::{Head, read_heads};

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_worktree_head_that_is_no_text_file_is_left_out() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let common = root.path();
        fs::write(common.join("HEAD"), "ref: refs/heads/main\n")?;
        let head = |name: &str| common.join("worktrees").join(name).join("HEAD");
        for name in ["binary", "fifo", "good", "huge", "link"] {
            fs::create_dir_all(head(name).parent().ok_or("no parent")?)?;
        }
        fs::write(head("binary"), [0xff, 0xfe])?;
        let made = eawf_layout::process::command("mkfifo")
            .arg(head("fifo"))
            .stdin(std::process::Stdio::null())
            .status()?;
        assert!(made.success());
        fs::write(head("good"), "ref: refs/heads/good\n")?;
        fs::write(head("huge"), vec![b'a'; 1 << 20])?;
        std::os::unix::fs::symlink(Path::new("../good/HEAD"), head("link"))?;

        let heads = tokio::time::timeout(Duration::from_secs(20), read_heads(common)).await??;

        let names: Vec<_> = heads.iter().map(|head| head.worktree.as_deref()).collect();
        assert_eq!(names, [None, Some("good")]);
        assert_eq!(heads[1].head, Head::Symbolic("refs/heads/good".to_owned()));
        Ok(())
    }

    /// Runs git in `cwd` with no configuration of the user or the system, off
    /// the runtime's workers, and returns its output.
    #[cfg(target_os = "linux")]
    async fn git(cwd: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let output = tokio::process::Command::from(eawf_layout::process::command("git"))
            .args(["-c", "user.name=eawf fixture", "-c", "user.email="])
            .args(args)
            .current_dir(cwd)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(std::process::Stdio::null())
            .output()
            .await?;
        if !output.status.success() {
            return Err(format!("git {args:?}: {output:?}").into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    /// Waits until the snapshot `observer` holds has the ref `name` at `id`.
    /// It is looked at without [`GitObserver::fresh`], which would check
    /// again by itself, so only the file watch can bring it.
    #[cfg(target_os = "linux")]
    async fn followed(observer: &super::GitObserver, name: &str, id: &str) {
        let holds = async || {
            let latest = observer.inner.latest.lock().await;
            latest.refs.iter().any(|at| at.name == name && at.id == id)
        };
        while !holds().await {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_follows_a_branch_in_a_new_ref_folder() -> Result<(), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        let main = root.path();
        let commit = ["commit", "--quiet", "--allow-empty", "-m", "first"];
        git(main, &["init", "--quiet", "--initial-branch=main"]).await?;
        git(main, &commit).await?;
        let first = git(main, &["rev-parse", "HEAD"]).await?;
        let watch = crate::watcher::FileWatch::start()?;
        let gate = std::sync::Arc::new(tokio::sync::Semaphore::new(super::GIT_CALLS_PER_HUB));
        let observer = super::GitObserver::start(main, Some(&watch), gate).await?;

        // The branch creates refs/heads/feature/, which the watch adds once
        // it appears.
        git(main, &["branch", "feature/x"]).await?;
        followed(&observer, "refs/heads/feature/x", &first).await;

        // The commit moves no ref, and the move rewrites a file in the new
        // folder only, so the folder's own watch is what can see it.
        let tree = [
            "commit-tree",
            "HEAD^{tree}",
            "-p",
            "HEAD",
            "-m",
            "on feature",
        ];
        let second = git(main, &tree).await?;
        git(main, &["update-ref", "refs/heads/feature/x", &second]).await?;
        followed(&observer, "refs/heads/feature/x", &second).await;
        Ok(())
    }
}
