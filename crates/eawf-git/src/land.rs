//! Landing a Task's commits on the branch the main checkout has checked out,
//! by cherry-pick.
//!
//! The checkout is the operator's own, so a landing never takes a file or a
//! commit of theirs, and one that is stopped at any point is finished or taken
//! back by the next call. The picks are made in the object store alone. Only
//! then is the checkout touched, under its `index.lock`, which keeps every
//! other git from committing there:
//!
//! 1. [`Record`] and a reference name the old and the new tip;
//! 2. the lock is taken, and the checkout is looked at again;
//! 3. [`READY`] says that [`OLD`] and [`NEW`] hold each changed file before and
//!    after, and the files are changed one by one;
//! 4. the branch moves, the index is put in place, and lock, reference and
//!    folder go.
//!
//! A file is first renamed into [`KEPT`] and looked at there, and the new one
//! is put at a name that is free, so an edit made at that very moment is
//! found and put back. Nothing is read, moved or written through a link: a
//! path below one names a file elsewhere, see [`barrier`]. Every call is a closed one: no hook, filter or merge
//! driver runs.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

use eawf_layout::Repo;
use eawf_model::keys::TaskKey;
use eawf_platform::replace::{self, sync_names};

use crate::closed::{self, os_name};
use crate::commit;
use crate::repo;
use crate::run::{self, CALL_LIMIT, GitError};

/// The first git whose `merge-tree` takes the base of a merge.
const OLDEST_GIT: (u32, u32) = (2, 40);

/// How often a landing starts again because the branch moved.
const RESTARTS: usize = 3;

/// The most paths a message names.
const PATHS_NAMED: usize = 20;

/// The most paths one git call is given, each up to twice, well below the
/// length of a command line on Windows.
const PATHS_PER_CALL: usize = 50;

/// The folder of the references that name an unfinished landing, by Task.
const LANDING_REFS: &str = "refs/eawf/land/";

/// What the only line of a landing's `index.lock` begins with.
const LOCK_LINE: &str = "eawf land ";

/// The file of the git directory a landing holds locked while it lives.
const TURN: &str = "eawf-landing";

/// How long another landing of the repository may take to end.
const TURN_WAIT: Duration = Duration::from_secs(5);

/// How often its lock is tried again.
const TURN_POLL: Duration = Duration::from_millis(20);

/// The folder of the git directory a landing works in. git takes it for the
/// git directory of a further worktree, with an index of its own.
const WORK: &str = "eawf-land";

/// The file of [`WORK`] that holds the [`Record`].
const RECORD: &str = "record";

/// The file of [`WORK`] that stands once [`OLD`] and [`NEW`] are complete.
/// Without it no file of the checkout was touched.
const READY: &str = "ready";

/// The folder of [`WORK`] with a copy of each changed file as it was.
const OLD: &str = "old";

/// The folder of [`WORK`] with each changed file as it will be.
const NEW: &str = "new";

/// The folder of [`WORK`] the replaced files are moved to.
const KEPT: &str = "kept";

/// The folder of [`WORK`] a landing that is taken back moves its files to.
const UNDONE: &str = "undone";

/// The folder of [`WORK`] with an index of only the paths a landing adds, on
/// which git applies the patterns of a sparse checkout.
const RULES: &str = "rules";

/// The mode of a commit of another repository in a tree.
const GITLINK_MODE: &str = "160000";

/// What a landing did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landed {
    /// The full hash of the commit the Task's work is in: the last one the
    /// landing made, or the tip of the branch when there was nothing to add.
    pub sha: String,
    /// The full hash of the tip of the Task branch that landed.
    pub source: String,
    /// The full hash of the tip of the branch before the landing.
    pub onto: String,
}

/// Why nothing landed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LandError {
    /// git is older than 2.40.
    #[error("landing needs git 2.40 or later, and this is {found}")]
    GitTooOld {
        /// What git says of its version.
        found: String,
    },
    /// The checkout has another branch checked out, or none.
    #[error(
        "the main checkout has {} checked out, not {expected}",
        found.as_deref().unwrap_or("no branch")
    )]
    BranchMismatch {
        /// The branch to land on.
        expected: String,
        /// The branch that is checked out.
        found: Option<String>,
    },
    /// Another git operation is under way in the checkout.
    #[error("the main checkout is busy: {what}")]
    Busy {
        /// What says so.
        what: String,
    },
    /// Tracked files of the checkout are changed or staged.
    #[error("the main checkout has uncommitted changes: {}", named(paths))]
    Dirty {
        /// The files.
        paths: Vec<String>,
    },
    /// Files git does not track are where the landing writes.
    #[error("untracked files are in the way of the landing: {}", named(paths))]
    UntrackedInWay {
        /// The files.
        paths: Vec<String>,
    },
    /// A commit of the Task is a merge.
    #[error("{commit} is a merge commit, which cannot be picked")]
    MergeCommit {
        /// The commit.
        commit: String,
    },
    /// A commit of the Task does not apply on the branch.
    #[error("{commit} conflicts with the branch in {}", named(paths))]
    Conflict {
        /// The commit.
        commit: String,
        /// The files in conflict.
        paths: Vec<String>,
    },
    /// The branch moved each time before the landing could take its turn.
    #[error("{branch} moved during each of {} attempts to land on it", RESTARTS + 1)]
    Raced {
        /// The branch.
        branch: String,
    },
    /// A file could not be read or written.
    #[error("cannot land because of {}: {detail}", .path.display())]
    File {
        /// The file.
        path: PathBuf,
        /// The operating system's message.
        detail: String,
    },
    /// A landing was stopped with files of the checkout changed, and only the
    /// operator can say what becomes of them.
    #[error("a landing that worked in {} cannot go on: {why}", .folder.display())]
    Unfinished {
        /// The folder the landing worked in, with the replaced files.
        folder: PathBuf,
        /// What is in the way and what to do about it.
        why: String,
    },
    /// A git call failed.
    #[error(transparent)]
    Git(#[from] GitError),
}

impl LandError {
    /// Returns the stable code of this refusal.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::GitTooOld { .. } => "land_git_too_old",
            Self::BranchMismatch { .. } => "land_branch_mismatch",
            Self::Busy { .. } => "land_checkout_busy",
            Self::Dirty { .. } => "land_checkout_dirty",
            Self::UntrackedInWay { .. } => "land_untracked_in_way",
            Self::MergeCommit { .. } => "land_merge_commit",
            Self::Conflict { .. } => "land_conflict",
            Self::Raced { .. } => "land_raced",
            Self::File { .. } => "land_file_failed",
            Self::Unfinished { .. } => "land_unfinished",
            Self::Git(_) => "land_git_failed",
        }
    }
}

/// Joins the first [`PATHS_NAMED`] of `paths` and counts the others.
fn named(paths: &[String]) -> String {
    let shown = paths[..paths.len().min(PATHS_NAMED)].join(", ");
    match paths.len().saturating_sub(PATHS_NAMED) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

/// Lands the commits of `task` on `branch`, which the checkout `main` has
/// checked out.
///
/// `main` is the absolute folder of the checkout, `source` the tip of the Task
/// branch and `base` the commit it started at. The commits after the merge base of `source` and `branch` are picked
/// oldest first, each with its author, author date and message. One that
/// changes nothing is left out, and so is one a commit after `base` with the
/// trailer `Task: <task>` already makes the same change as, unless `source` is
/// made on that one; when nothing is
/// left, nothing moves.
///
/// A landing of the repository that was stopped is first finished or taken
/// back, so a repeat of a stopped call lands once. Calls for one repository
/// take turns.
///
/// # Errors
///
/// Returns a [`LandError`]. The branch, the files and the index are then as
/// they were, with these exceptions: after [`LandError::Git`] and
/// [`LandError::File`] the lock and the reference may stand, for the next call
/// to finish or take back; and files of a stopped landing that this call took
/// back are at their old version again.
pub fn land(
    main: &Path,
    branch: &str,
    task: &TaskKey,
    source: &str,
    base: &str,
) -> Result<Landed, LandError> {
    land_watched(main, branch, task, (source, base), &mut |_| {})
}

/// What a landing has just done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// It stored the new tip in its reference.
    Ref,
    /// It took the lock of the index.
    Lock,
    /// It changed one more file.
    File,
    /// It moved the branch.
    Branch,
    /// It put the index in place.
    Index,
}

/// [`land`], which tells `watch` of each [`Step`].
///
/// # Errors
///
/// As [`land`].
fn land_watched(
    main: &Path,
    branch: &str,
    task: &TaskKey,
    (source, base): (&str, &str),
    watch: &mut dyn FnMut(Step),
) -> Result<Landed, LandError> {
    let mut landing = open(main, branch, task, watch)?;
    let source = landing.commit(source)?;
    let base = landing.commit(base)?;
    for _ in 0..=RESTARTS {
        if let Some(landed) = landing.attempt(&source, &base)? {
            return Ok(landed);
        }
    }
    Err(LandError::Raced {
        branch: branch.to_owned(),
    })
}

/// Checks git and the branch of `main` and takes the turn of the repository.
///
/// # Errors
///
/// Returns the refusals of [`refuse_old_git`], [`refuse_branch`] and
/// [`take_turn`].
fn open<'a>(
    main: &'a Path,
    branch: &'a str,
    task: &'a TaskKey,
    watch: &'a mut dyn FnMut(Step),
) -> Result<Landing<'a>, LandError> {
    refuse_old_git(main)?;
    refuse_branch(main, branch)?;
    let Some(location) = repo::locate(main)? else {
        return Err(LandError::BranchMismatch {
            expected: branch.to_owned(),
            found: None,
        });
    };
    Ok(Landing {
        main,
        branch,
        task,
        turn: take_turn(&location.git_dir)?,
        work: location.git_dir.join(WORK),
        lock: location.git_dir.join("index.lock"),
        git_dir: location.git_dir,
        common_dir: location.common_dir,
        watch,
    })
}

/// Checks that git is at least [`OLDEST_GIT`].
///
/// # Errors
///
/// Returns [`LandError::GitTooOld`] when it is not and [`LandError::Git`]
/// when it does not say.
fn refuse_old_git(main: &Path) -> Result<(), LandError> {
    let args = ["version"];
    let found = run::success(&args, run::bounded(main, &args)?)?;
    if version(&found).is_some_and(|version| version >= OLDEST_GIT) {
        return Ok(());
    }
    Err(LandError::GitTooOld {
        found: found.trim().to_owned(),
    })
}

/// Reads the first two numbers of `git version <version>`.
fn version(printed: &str) -> Option<(u32, u32)> {
    let mut numbers = printed.trim().strip_prefix("git version ")?.split('.');
    Some((numbers.next()?.parse().ok()?, numbers.next()?.parse().ok()?))
}

/// Checks that `main` has `branch` checked out.
///
/// # Errors
///
/// Returns [`LandError::BranchMismatch`] when it has not and
/// [`LandError::Git`] when git does not say.
fn refuse_branch(main: &Path, branch: &str) -> Result<(), LandError> {
    let args = ["symbolic-ref", "--quiet", "HEAD"];
    let output = run::bounded(main, &args)?;
    let head = match output.status {
        Some(0) => Some(output.stdout.trim().to_owned()),
        // The head is detached.
        Some(1) => None,
        _ => return Err(run::failed(&args, &output).into()),
    };
    if head.as_deref() == Some(format!("refs/heads/{branch}").as_str()) {
        return Ok(());
    }
    Err(LandError::BranchMismatch {
        expected: branch.to_owned(),
        found: head.map(|head| {
            head.strip_prefix("refs/heads/")
                .map_or(head.clone(), str::to_owned)
        }),
    })
}

/// Takes the turn of the repository whose git directory is `git_dir`, given up
/// when the file and its copies are closed. A git of a landing that is gone
/// has one until it ends.
///
/// # Errors
///
/// Returns [`LandError::Busy`] when another landing keeps it for
/// [`TURN_WAIT`] and [`LandError::File`] when the file cannot be locked.
fn take_turn(git_dir: &Path) -> Result<File, LandError> {
    let path = git_dir.join(TURN);
    let file = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .map_err(at(&path))?;
    let deadline = Instant::now() + TURN_WAIT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(TURN_POLL);
            }
            Err(TryLockError::WouldBlock) => {
                return Err(LandError::Busy {
                    what: "another landing is under way".to_owned(),
                });
            }
            Err(TryLockError::Error(error)) => return Err(at(&path)(error)),
        }
    }
}

/// Makes the [`LandError::File`] of an error at `path`.
fn at(path: &Path) -> impl Fn(io::Error) -> LandError {
    move |error| LandError::File {
        path: path.to_path_buf(),
        detail: error.to_string(),
    }
}

/// A landing that is under way, as the next one finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    /// The key of the Task, in lower case.
    task: String,
    /// The tip of the Task branch.
    source: String,
    /// The tip of the branch before.
    onto: String,
    /// The tip of the branch after.
    sha: String,
}

impl Record {
    fn line(&self) -> String {
        format!("{} {} {} {}\n", self.task, self.source, self.onto, self.sha)
    }

    fn parse(text: &str) -> Option<Self> {
        let mut words = text.strip_suffix('\n')?.split(' ').map(str::to_owned);
        let record = Self {
            task: words.next()?,
            source: words.next()?,
            onto: words.next()?,
            sha: words.next()?,
        };
        words.next().is_none().then_some(record)
    }

    fn reference(&self) -> String {
        format!("{LANDING_REFS}{}", self.task)
    }

    fn landed(&self) -> Landed {
        Landed {
            sha: self.sha.clone(),
            source: self.source.clone(),
            onto: self.onto.clone(),
        }
    }
}

/// One commit to pick.
struct Own {
    sha: String,
    parent: String,
}

/// Commits of the branch that landed a part of the Task before.
struct Earlier {
    /// The last one.
    sha: String,
    /// The parent of the first one.
    onto: String,
}

/// The mode and hash of a path in a tree or an index.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Blob {
    mode: String,
    oid: String,
}

/// An entry of an index.
struct Indexed {
    /// Whether a sparse checkout leaves the file out.
    skipped: bool,
    /// Whether git looks at the file, neither left out nor assumed unchanged.
    watched: bool,
    blob: Blob,
}

/// A path the landing changes.
struct Change {
    /// The path as git prints it.
    name: Vec<u8>,
    /// The path relative to the checkout.
    path: PathBuf,
    /// What the old tip has there.
    old: Option<Blob>,
    /// What the new tip has there.
    new: Option<Blob>,
    /// Whether the checkout leaves the file out, as a sparse one does.
    absent: bool,
}

impl Change {
    /// Whether the checkout has a file here before the landing.
    fn had_file(&self) -> bool {
        !self.absent && is_file(self.old.as_ref())
    }

    /// Whether it has one after.
    fn has_file(&self) -> bool {
        !self.absent && is_file(self.new.as_ref())
    }

    /// What `git update-index --cacheinfo` takes for the new version.
    fn entry(&self) -> Option<OsString> {
        let blob = self.new.as_ref()?;
        let mut entry = OsString::from(format!("{},{},", blob.mode, blob.oid));
        entry.push(os_name(&self.name));
        Some(entry)
    }

    fn shown(&self) -> String {
        shown(&self.name)
    }
}

/// Whether `blob` is a file or a link, not a commit of another repository,
/// whose files a landing leaves alone.
fn is_file(blob: Option<&Blob>) -> bool {
    blob.is_some_and(|blob| blob.mode != GITLINK_MODE)
}

/// The path git printed as `name`, for a message.
fn shown(name: &[u8]) -> String {
    String::from_utf8_lossy(name).into_owned()
}

/// The path git printed as `name`, with the separators of this system, which
/// alone a verbatim Windows path may have.
fn native(name: &[u8]) -> PathBuf {
    name.split(|byte| *byte == b'/').map(os_name).collect()
}

/// What stands at a path.
#[derive(PartialEq, Eq)]
enum Entry {
    File { bytes: Vec<u8>, executable: bool },
    Link(PathBuf),
    Other,
}

/// Reads what stands at `path`; `None` for nothing and for a folder, which git
/// does not track.
///
/// # Errors
///
/// Returns the system's error when it cannot be read.
fn entry(path: &Path) -> io::Result<Option<Entry>> {
    let Some(found) = metadata(path)? else {
        return Ok(None);
    };
    if found.is_dir() {
        return Ok(None);
    }
    if found.is_symlink() {
        return fs::read_link(path).map(|target| Some(Entry::Link(target)));
    }
    if !found.is_file() {
        return Ok(Some(Entry::Other));
    }
    #[cfg(unix)]
    let executable = {
        use std::os::unix::fs::PermissionsExt as _;
        found.permissions().mode() & 0o100 != 0
    };
    #[cfg(not(unix))]
    let executable = false;
    fs::read(path).map(|bytes| Some(Entry::File { bytes, executable }))
}

/// Returns the metadata of `path` itself, or `None` when nothing is there.
///
/// # Errors
///
/// Returns the system's error when it cannot be told.
fn metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(found) => Ok(Some(found)),
        // A parent can be a file, where a tree turns one into a folder.
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Returns the first folder above `path`, relative to `root`, at which
/// something else stands, or `None`. A link is something else, whatever it
/// leads to, and so is a Windows junction, which the standard library calls a
/// link too.
///
/// # Errors
///
/// Returns the system's error when it cannot be told.
fn barrier(root: &Path, path: &Path) -> io::Result<Option<PathBuf>> {
    let mut folder = PathBuf::new();
    for name in path.parent().into_iter().flat_map(Path::iter) {
        folder.push(name);
        match metadata(&root.join(&folder))? {
            Some(found) if found.is_dir() => {}
            Some(_) => return Ok(Some(folder)),
            None => return Ok(None),
        }
    }
    Ok(None)
}

/// [`metadata`] of `path` in `root`, where nothing is below a [`barrier`].
///
/// # Errors
///
/// As [`metadata`].
fn metadata_in(root: &Path, path: &Path) -> io::Result<Option<fs::Metadata>> {
    if barrier(root, path)?.is_some() {
        return Ok(None);
    }
    metadata(&root.join(path))
}

/// [`entry`] at `path` in `root`, where nothing is below a [`barrier`].
///
/// # Errors
///
/// As [`entry`].
fn entry_in(root: &Path, path: &Path) -> io::Result<Option<Entry>> {
    if barrier(root, path)?.is_some() {
        return Ok(None);
    }
    entry(&root.join(path))
}

/// Has the system write the file `path` to its disk.
///
/// # Errors
///
/// Returns the system's error.
fn sync(path: &Path) -> io::Result<()> {
    // Windows syncs only what is open for writing, which a file nobody may
    // write cannot be; Unix syncs that one too.
    let written = File::options()
        .read(true)
        .write(cfg!(windows))
        .open(path)
        .and_then(|file| file.sync_all());
    match written {
        Err(error) if cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied => Ok(()),
        written => written,
    }
}

/// What `synced`, the sync of `path`, gave, or nothing to do when `path` is
/// not there.
///
/// # Errors
///
/// Returns [`LandError::File`] when it cannot be synced.
fn if_there(path: &Path, synced: io::Result<()>) -> Result<(), LandError> {
    match synced {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        synced => synced.map_err(at(path)),
    }
}

/// Why [`sync_objects`] did not end.
pub(crate) enum Unsynced {
    /// git did not name the objects.
    Git(GitError),
    /// The system did not write this file or folder to its disk.
    File(PathBuf, io::Error),
}

impl From<GitError> for Unsynced {
    fn from(error: GitError) -> Self {
        Self::Git(error)
    }
}

impl From<Unsynced> for LandError {
    fn from(unsynced: Unsynced) -> Self {
        match unsynced {
            Unsynced::Git(error) => error.into(),
            Unsynced::File(path, error) => at(&path)(error),
        }
    }
}

/// Has the system write to its disk what the commits up to `commit` that are
/// not in `base` are made of, in the repository of `main`. `git merge-tree`
/// does not, nor does the git of an operator, and no git does it for an object
/// that is there already. One in a pack is left out, as git syncs its packs.
///
/// # Errors
///
/// Returns [`Unsynced::File`] when an object cannot be synced and
/// [`Unsynced::Git`] when git cannot name them.
pub(crate) fn sync_objects(main: &Path, commit: &str, base: &str) -> Result<(), Unsynced> {
    let synced = |path: &Path, synced: io::Result<()>| match synced {
        Err(error) if error.kind() != io::ErrorKind::NotFound => {
            Err(Unsynced::File(path.to_path_buf(), error))
        }
        Ok(()) | Err(_) => Ok(()),
    };
    let store = commit::object_dir(main)?;
    let before = format!("^{base}");
    let args = [
        "rev-list",
        "--objects",
        "--no-object-names",
        commit,
        &before,
    ];
    let listed = closed::checked(main, &args, CALL_LIMIT)?;
    let mut folders = BTreeSet::from([store.clone()]);
    for (folder, name) in listed.lines().filter_map(|hash| hash.split_at_checked(2)) {
        let folder = store.join(folder);
        let object = folder.join(name);
        synced(&object, sync(&object))?;
        folders.insert(folder);
    }
    folders
        .iter()
        .try_for_each(|folder| synced(folder, sync_names(folder)))
}

/// Has the system write the names in each folder of `root` above one of
/// `changes` to its disk.
///
/// # Errors
///
/// Returns the system's error.
fn sync_folders(root: &Path, changes: &[Change]) -> io::Result<()> {
    let folders: BTreeSet<&Path> = changes
        .iter()
        .flat_map(|change| change.path.ancestors().skip(1))
        .collect();
    for folder in folders {
        if !metadata_in(root, folder)?.is_some_and(|found| found.is_dir()) {
            continue;
        }
        match sync_names(&root.join(folder)) {
            // A folder nobody may list can still take files.
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
            synced => synced?,
        }
    }
    Ok(())
}

/// Makes the link `to`, which must not exist, with the target of the link
/// `from`.
///
/// # Errors
///
/// Returns the system's error, as when something stands at `to`.
fn copy_link(from: &Path, to: &Path) -> io::Result<()> {
    let target = fs::read_link(from)?;
    #[cfg(unix)]
    return std::os::unix::fs::symlink(target, to);
    #[cfg(windows)]
    {
        use std::os::windows::fs::{FileTypeExt as _, symlink_dir, symlink_file};
        if fs::symlink_metadata(from)?.file_type().is_symlink_dir() {
            symlink_dir(target, to)
        } else {
            symlink_file(target, to)
        }
    }
}

/// Makes the missing folders above `path`.
///
/// # Errors
///
/// Returns the system's error.
fn make_parents(path: &Path) -> io::Result<()> {
    path.parent().map_or(Ok(()), fs::create_dir_all)
}

/// Copies the file or link `from` to `to`, whose missing folders are made, and
/// has it written to the disk.
///
/// # Errors
///
/// Returns the system's error.
fn copy(from: &Path, to: &Path) -> io::Result<()> {
    make_parents(to)?;
    if fs::symlink_metadata(from)?.is_symlink() {
        return copy_link(from, to);
    }
    fs::copy(from, to)?;
    sync(to)
}

/// Moves `from` to `to` only if nothing is there, whose missing folders are
/// made. For a file this is one step on a file system with hard links. On one
/// without them, and for anything but a file, `to` is looked at and then
/// renamed over: a file made there in that instant is lost.
///
/// # Errors
///
/// Returns [`io::ErrorKind::AlreadyExists`] when something is at `to`, and the
/// system's error.
fn put(from: &Path, to: &Path) -> io::Result<()> {
    make_parents(to)?;
    if fs::symlink_metadata(from)?.is_file() {
        match fs::hard_link(from, to) {
            Ok(()) => return fs::remove_file(from),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => return Err(error),
            Err(_) => {}
        }
    }
    if metadata(to)?.is_some() {
        return Err(io::ErrorKind::AlreadyExists.into());
    }
    fs::rename(from, to)
}

/// Removes the folder `path` with all it holds, if it is there.
///
/// # Errors
///
/// Returns [`LandError::File`] when it cannot be removed.
fn remove_folder(path: &Path) -> Result<(), LandError> {
    match fs::remove_dir_all(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(at(path)(error)),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Removes the file `path`, if it is there.
///
/// # Errors
///
/// Returns [`LandError::File`] when it cannot be removed.
fn remove_file(path: &Path) -> Result<(), LandError> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(at(path)(error)),
        Ok(()) | Err(_) => Ok(()),
    }
}

/// Where a path of a stopped landing is between its two versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// The checkout has the old version.
    Old,
    /// The old version was moved to [`KEPT`], and the new one is not there.
    Taken,
    /// The checkout has the new version.
    New,
    /// The checkout has something else.
    Other,
}

/// What [`Landing::prepare`] made of the commits to pick.
struct Prepared {
    /// The new tip; the old one when nothing was picked.
    sha: String,
    changes: Vec<Change>,
}

/// One call of [`land`].
struct Landing<'a> {
    main: &'a Path,
    branch: &'a str,
    task: &'a TaskKey,
    git_dir: PathBuf,
    common_dir: PathBuf,
    /// The [`WORK`] folder.
    work: PathBuf,
    /// The lock file of the index.
    lock: PathBuf,
    /// The locked [`TURN`] file.
    turn: File,
    watch: &'a mut dyn FnMut(Step),
}

impl Landing<'_> {
    /// Runs the closed call `args` on the checkout, whatever its status.
    ///
    /// # Errors
    ///
    /// As [`closed::in_turn`].
    fn call<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Output, GitError> {
        closed::in_turn(&self.turn, self.main, args, CALL_LIMIT)
    }

    /// Runs the closed call `args` and returns its standard output.
    ///
    /// # Errors
    ///
    /// As [`Self::call`], and [`GitError::Failed`] when git fails.
    fn printed<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Vec<u8>, GitError> {
        let output = self.call(args)?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        Err(run::failed(args, &run::decoded(&output)))
    }

    /// [`Self::printed`] as text without the line end.
    ///
    /// # Errors
    ///
    /// As [`Self::printed`].
    fn text<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<String, GitError> {
        let printed = self.printed(args)?;
        Ok(String::from_utf8_lossy(&printed).trim().to_owned())
    }

    /// Returns the call `args` with the index of [`WORK`] on the files of
    /// `tree`.
    fn apart<S: AsRef<OsStr>>(&self, tree: &Path, args: &[S]) -> Vec<OsString> {
        Self::within(&self.work, tree, args)
    }

    /// Returns the call `args` with the git directory `own` on the files of
    /// `tree`.
    fn within<S: AsRef<OsStr>>(own: &Path, tree: &Path, args: &[S]) -> Vec<OsString> {
        let mut git_dir = OsString::from("--git-dir=");
        git_dir.push(own);
        let mut work_tree = OsString::from("--work-tree=");
        work_tree.push(tree);
        [git_dir, work_tree, "--literal-pathspecs".into()]
            .into_iter()
            .chain(args.iter().map(|arg| arg.as_ref().to_owned()))
            .collect()
    }

    /// Runs `args` followed by `more` as [`Self::apart`], in as many calls as
    /// `more` needs, and returns what they print.
    ///
    /// # Errors
    ///
    /// As [`Self::printed`].
    fn each(&self, tree: &Path, args: &[&str], more: &[OsString]) -> Result<Vec<u8>, GitError> {
        let mut printed = Vec::new();
        for some in more.chunks(PATHS_PER_CALL) {
            let mut call = self.apart(tree, args);
            call.extend(some.iter().cloned());
            printed.extend(self.printed(&call)?);
        }
        Ok(printed)
    }

    /// Returns the full hash of the commit `name`.
    ///
    /// # Errors
    ///
    /// As [`Self::printed`].
    fn commit(&self, name: &str) -> Result<String, GitError> {
        self.text(&["rev-parse", "--verify", &format!("{name}^{{commit}}")])
    }

    /// Returns the commit the branch is at.
    ///
    /// # Errors
    ///
    /// As [`Self::printed`].
    fn tip(&self) -> Result<String, GitError> {
        self.commit(&format!("refs/heads/{}", self.branch))
    }

    /// Lands `source` once, or finds that it landed. `None` when the branch
    /// moved meanwhile and nothing was changed.
    ///
    /// # Errors
    ///
    /// As [`land`].
    fn attempt(&mut self, source: &str, base: &str) -> Result<Option<Landed>, LandError> {
        refuse_branch(self.main, self.branch)?;
        self.refuse_busy()?;
        if let Some(landed) = self.settle(source)? {
            return Ok(Some(landed));
        }
        let tip = self.tip()?;
        let own = self.own_commits(&tip, source)?;
        let (known, open) = self.landed_before(&tip, base, source, own)?;
        if open.is_empty()
            && let Some(Earlier { sha, onto }) = known
        {
            return Ok(Some(Landed {
                sha,
                source: source.to_owned(),
                onto,
            }));
        }
        let prepared = match self.prepare(&tip, &open) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.clear()?;
                // A commit made meanwhile looks like staged changes.
                if matches!(error, LandError::Dirty { .. }) && self.tip()? != tip {
                    return Ok(None);
                }
                return Err(error);
            }
        };
        if prepared.sha == tip {
            self.clear()?;
            let Earlier { sha, onto } = known.unwrap_or_else(|| Earlier {
                sha: tip.clone(),
                onto: tip,
            });
            return Ok(Some(Landed {
                sha,
                source: source.to_owned(),
                onto,
            }));
        }
        let record = Record {
            task: self.task.as_str().to_lowercase(),
            source: source.to_owned(),
            onto: tip,
            sha: prepared.sha,
        };
        let mut changes = prepared.changes;
        sync_objects(self.main, &record.sha, &record.onto)?;
        // The reference must not outlive a record the system did not write yet.
        let file = self.work.join(RECORD);
        fs::write(&file, record.line())
            .and_then(|()| sync(&file))
            .and_then(|()| sync_names(&self.work))
            .and_then(|()| sync_names(&self.git_dir))
            .map_err(at(&file))?;
        self.printed(&["update-ref", "--no-deref", &record.reference(), &record.sha])?;
        (self.watch)(Step::Ref);
        let checked = self.take_lock().and_then(|()| {
            (self.watch)(Step::Lock);
            self.check_locked(&record, &mut changes)
        });
        match checked {
            Ok(true) => self.finish(&record, &changes),
            Ok(false) => {
                self.withdraw(&record, &changes)?;
                Ok(None)
            }
            Err(error) => {
                self.withdraw(&record, &changes)?;
                Err(error)
            }
        }
    }

    /// Checks that nothing else is under way in the checkout.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::Busy`] when a merge, rebase, pick or bisect is
    /// open or a lock of another program stands.
    fn refuse_busy(&self) -> Result<(), LandError> {
        if let Some(entry) = commit::operation(&self.git_dir) {
            return Err(LandError::Busy {
                what: format!("{entry} is in its git directory"),
            });
        }
        if self.lock_stands()? && !self.lock_is_own() {
            return Err(LandError::Busy {
                what: "another git holds its index.lock".to_owned(),
            });
        }
        Ok(())
    }

    /// Whether the index is locked.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::File`] when that cannot be told.
    fn lock_stands(&self) -> Result<bool, LandError> {
        Ok(metadata(&self.lock).map_err(at(&self.lock))?.is_some())
    }

    /// Whether the lock of the index is one of a landing: this one, as each
    /// other is gone when this one has its turn.
    fn lock_is_own(&self) -> bool {
        // What cannot be read is held open by another program.
        fs::read_to_string(&self.lock).is_ok_and(|text| {
            text.strip_prefix(LOCK_LINE)
                .and_then(|text| text.strip_suffix('\n'))
                .is_some_and(|task| task.parse::<TaskKey>().is_ok())
        })
    }

    /// Takes the lock of the index, unless an earlier landing left it.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::Busy`] when another program has it.
    fn take_lock(&self) -> Result<(), LandError> {
        // Made whole and then put there, so it never stands without its line.
        let made = self.work.join("lock");
        fs::write(&made, format!("{LOCK_LINE}{}\n", self.task))
            .and_then(|()| sync(&made))
            .map_err(at(&made))?;
        match put(&made, &self.lock) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => self.refuse_busy(),
            put => put.map_err(at(&self.lock)),
        }
    }

    /// Removes the lock, the reference and the folder of the landing `record`,
    /// which made `changes`, once [`Self::rescue`] left nothing there.
    ///
    /// # Errors
    ///
    /// As [`Self::rescue`], with nothing removed, and [`LandError`] when one
    /// cannot be removed.
    fn withdraw(&self, record: &Record, changes: &[Change]) -> Result<(), LandError> {
        self.rescue(changes)?;
        // From here on there is nothing left to finish.
        remove_file(&self.work.join(READY))?;
        self.unlock()?;
        self.printed(&["update-ref", "--no-deref", "-d", &record.reference()])?;
        self.clear()
    }

    /// Puts back what was moved to [`KEPT`] or [`UNDONE`] for one of `changes`
    /// and is not the version that was to be moved: an edit made just before
    /// the move, or by a program that still had the file open.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::Unfinished`] when something else is at the place of
    /// one or a link stands above it, and [`LandError::File`] when a file
    /// cannot be read or moved. That one is then still in the folder.
    fn rescue(&self, changes: &[Change]) -> Result<(), LandError> {
        let mut stuck = Vec::new();
        let mut put_back = false;
        for (folder, version) in [(KEPT, OLD), (UNDONE, NEW)] {
            for change in changes {
                let moves = if folder == KEPT {
                    change.had_file()
                } else {
                    change.has_file()
                };
                let from = self.work.join(folder);
                let moved = from.join(&change.path);
                // A folder counts too, as somebody can have put one there.
                if !moves
                    || metadata_in(&from, &change.path)
                        .map_err(at(&moved))?
                        .is_none()
                {
                    continue;
                }
                let found = entry(&moved).map_err(at(&moved))?;
                let version = self.work.join(version);
                if found.is_some()
                    && found == entry_in(&version, &change.path).map_err(at(&version))?
                {
                    continue;
                }
                let here = self.main.join(&change.path);
                let present = entry_in(self.main, &change.path).map_err(at(&here))?;
                if found.is_some() && found == present {
                    continue;
                }
                if barrier(self.main, &change.path)
                    .map_err(at(&here))?
                    .is_some()
                {
                    stuck.push(format!("{folder}/{}", change.shown()));
                    continue;
                }
                match put(&moved, &here) {
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                        stuck.push(format!("{folder}/{}", change.shown()));
                    }
                    put => {
                        put.map_err(at(&here))?;
                        put_back = true;
                    }
                }
            }
        }
        if put_back {
            sync_folders(self.main, changes).map_err(at(self.main))?;
        }
        if stuck.is_empty() {
            return Ok(());
        }
        Err(LandError::Unfinished {
            folder: self.work.clone(),
            why: format!(
                "it holds an edit whose place in the checkout is taken: {}; move it out of that folder",
                named(&stuck)
            ),
        })
    }

    /// Removes the lock of the index if it is a landing's.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::File`] when it cannot be removed.
    fn unlock(&self) -> Result<(), LandError> {
        if self.lock_is_own() {
            remove_file(&self.lock)?;
        }
        Ok(())
    }

    /// Removes [`WORK`], first what says that there is something to finish.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::File`] when it cannot be removed.
    fn clear(&self) -> Result<(), LandError> {
        remove_file(&self.work.join(READY))?;
        remove_file(&self.work.join(RECORD))?;
        remove_folder(&self.work)
    }

    /// Finishes or takes back a landing that was stopped. Returns what it did
    /// when it was the one of `source` for this Task and is finished now.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::Dirty`] when the checkout has a change of somebody
    /// else, after the files of the landing were taken back,
    /// [`LandError::Unfinished`] when files were changed and nothing says by
    /// which landing, or as [`Self::rescue`], and as [`land`].
    fn settle(&mut self, source: &str) -> Result<Option<Landed>, LandError> {
        let record = fs::read_to_string(self.work.join(RECORD))
            .ok()
            .and_then(|text| Record::parse(&text));
        let reference = record.as_ref().map_or_else(
            || format!("{LANDING_REFS}{}", self.task.as_str().to_lowercase()),
            Record::reference,
        );
        let marked = repo::branch_commit(self.main, &reference, CALL_LIMIT)?;
        let ready = metadata(&self.work.join(READY))
            .map_err(at(&self.work))?
            .is_some();
        if ready && record.is_none() {
            return Err(LandError::Unfinished {
                folder: self.work.clone(),
                why: "its record cannot be read; compare the checkout with its branch, then remove that folder and the index.lock beside it".to_owned(),
            });
        }
        // One of the two stands from before the first change to after the last
        // one, so without them nothing is left to do.
        let unfinished = |record: &Record| ready || marked.as_ref() == Some(&record.sha);
        let Some(record) = record.filter(unfinished) else {
            self.unlock()?;
            if marked.is_some() {
                self.printed(&["update-ref", "--no-deref", "-d", &reference])?;
            }
            self.clear()?;
            return Ok(None);
        };
        let same = record.task == self.task.as_str().to_lowercase() && record.source == source;
        let tip = self.tip()?;
        let mut changes = self.changes(&record.onto, &record.sha)?;
        // The system may have lost some of these files with its power, as
        // only a repeat needs them on the disk.
        self.write_new(&record.sha, &changes)?;
        // Before a file is moved over one that is there.
        self.rescue(&changes)?;
        if self.is_ancestor(&record.sha, &tip)? {
            // The files were done before the branch moved.
            self.finish_index(&record, &changes, &tip)?;
            self.withdraw(&record, &changes)?;
            return Ok(same.then(|| record.landed()));
        }
        if !ready {
            self.withdraw(&record, &changes)?;
            return Ok(None);
        }
        self.take_lock()?;
        self.copy_index()?;
        self.mark_absent(&mut changes)?;
        if !same || tip != record.onto {
            self.take_back(&record, &changes, &tip)?;
            self.withdraw(&record, &changes)?;
            return Ok(None);
        }
        let foreign = self.foreign(&record.onto, &changes)?;
        if !foreign.is_empty() {
            self.take_back(&record, &changes, &tip)?;
            self.withdraw(&record, &changes)?;
            return Err(LandError::Dirty { paths: foreign });
        }
        self.finish(&record, &changes)
    }

    /// Whether the commit `old` is `new` or before it.
    ///
    /// # Errors
    ///
    /// As [`Self::printed`].
    fn is_ancestor(&self, old: &str, new: &str) -> Result<bool, GitError> {
        let args = ["merge-base", "--is-ancestor", old, new];
        let output = self.call(&args)?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(run::failed(&args, &run::decoded(&output))),
        }
    }

    /// Returns the commits after the merge base of `tip` and `source`, oldest
    /// first.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::MergeCommit`] when one is a merge and
    /// [`LandError::Git`] when git fails, as when there is no merge base.
    fn own_commits(&self, tip: &str, source: &str) -> Result<Vec<Own>, LandError> {
        let base = self.text(&["merge-base", tip, source])?;
        let listed = self.text(&[
            "rev-list",
            "--reverse",
            "--topo-order",
            "--parents",
            source,
            &format!("^{base}"),
        ])?;
        listed
            .lines()
            .map(|line| {
                let mut words = line.split(' ').map(str::to_owned);
                match (words.next(), words.next(), words.next()) {
                    (Some(sha), Some(parent), None) => Ok(Own { sha, parent }),
                    (sha, _, _) => Err(LandError::MergeCommit {
                        commit: sha.unwrap_or_default(),
                    }),
                }
            })
            .collect()
    }

    /// Splits `own` into those that a commit after `base` on the branch at
    /// `tip` landed and the others. That commit has this Task's trailer and is
    /// what a pick onto its parent gives. One that `source` is made on does not
    /// count: the same change after it is new work.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::Git`] when git fails.
    fn landed_before(
        &self,
        tip: &str,
        base: &str,
        source: &str,
        own: Vec<Own>,
    ) -> Result<(Option<Earlier>, Vec<Own>), LandError> {
        let listed = self.text(&[
            "rev-list",
            "--reverse",
            "--topo-order",
            "--min-parents=1",
            "--max-parents=1",
            "--no-commit-header",
            "--format=%H %P %T %(trailers:key=Task,valueonly,separator=%x20)",
            tip,
            &format!("^{base}"),
            &format!("^{source}"),
        ])?;
        let mut landed = listed.lines().filter_map(|line| {
            let mut words = line.split_whitespace();
            let (sha, parent, tree) = (words.next()?, words.next()?, words.next()?);
            words
                .any(|task| task == self.task.as_str())
                .then_some((sha, parent, tree))
        });
        let mut known: Option<Earlier> = None;
        let mut open = Vec::new();
        for own in own {
            // Both are in the order they were made in.
            let mut rest = landed.clone();
            let mut found = None;
            for (sha, parent, tree) in rest.by_ref() {
                if matches!(self.pick(parent, &own)?, Pick::Tree(picked) if picked == tree) {
                    found = Some((sha, parent));
                    break;
                }
            }
            match found {
                Some((sha, parent)) => {
                    landed = rest;
                    let onto = known.map_or_else(|| parent.to_owned(), |known| known.onto);
                    known = Some(Earlier {
                        sha: sha.to_owned(),
                        onto,
                    });
                }
                None => open.push(own),
            }
        }
        Ok((known, open))
    }

    /// Merges the change of `own` into the commit `onto`, in the object store
    /// alone.
    ///
    /// # Errors
    ///
    /// As [`Self::printed`].
    fn pick(&self, onto: &str, own: &Own) -> Result<Pick, GitError> {
        let args = [
            "merge-tree",
            "--write-tree",
            "--name-only",
            "-z",
            "--no-messages",
            &format!("--merge-base={}", own.parent),
            onto,
            &own.sha,
        ];
        let output = self.call(&args)?;
        let mut fields = output
            .stdout
            .split(|byte| *byte == 0)
            .filter(|field| !field.is_empty())
            .map(shown);
        match (output.status.code(), fields.next()) {
            (Some(0), Some(tree)) => Ok(Pick::Tree(tree)),
            (Some(1), Some(_)) => {
                let paths: BTreeSet<String> = fields.collect();
                Ok(Pick::Conflict(paths.into_iter().collect()))
            }
            _ => Err(run::failed(&args, &run::decoded(&output))),
        }
    }

    /// Checks the files of the checkout, picks `open` onto `tip` and writes
    /// the files of the result into [`NEW`]. Outside the object store and
    /// [`WORK`] nothing is changed.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::Dirty`], [`LandError::Conflict`] and
    /// [`LandError::UntrackedInWay`], and as [`Self::printed`].
    fn prepare(&self, tip: &str, open: &[Own]) -> Result<Prepared, LandError> {
        self.make_work(tip)?;
        self.copy_index()?;
        let paths = self.foreign(tip, &[])?;
        if !paths.is_empty() {
            return Err(LandError::Dirty { paths });
        }
        let mut sha = tip.to_owned();
        let mut tree = self.text(&["rev-parse", &format!("{tip}^{{tree}}")])?;
        for own in open {
            match self.pick(&sha, own)? {
                Pick::Conflict(paths) => {
                    return Err(LandError::Conflict {
                        commit: own.sha.clone(),
                        paths,
                    });
                }
                Pick::Tree(picked) if picked == tree => {}
                Pick::Tree(picked) => {
                    sha = self.write_commit(&picked, &sha, own)?;
                    tree = picked;
                }
            }
        }
        let mut changes = Vec::new();
        if sha != tip {
            changes = self.changes(tip, &sha)?;
            self.mark_absent(&mut changes)?;
            self.refuse_in_way(&changes)?;
            self.write_new(&sha, &changes)?;
        }
        Ok(Prepared { sha, changes })
    }

    /// Writes the commit that has `tree`, the parent `parent` and the author,
    /// encoding and message of `own`, byte for byte, and returns its hash.
    /// `git commit-tree` takes an author from its environment only, and
    /// writes the message anew.
    ///
    /// # Errors
    ///
    /// As [`Self::printed`], as when no committer is configured.
    fn write_commit(&self, tree: &str, parent: &str, own: &Own) -> Result<String, LandError> {
        let args = ["var", "GIT_COMMITTER_IDENT"];
        let committer = run::success(&args, run::bounded(self.main, &args)?)?;
        let from = self.printed(&["cat-file", "commit", &own.sha])?;
        let end = from
            .windows(2)
            .position(|two| two == b"\n\n")
            .unwrap_or(from.len());
        let (headers, message) = from.split_at(end);
        // Of the other headers only the encoding still holds: a signature or
        // a merged tag is one of the other commit.
        let header = |name: &[u8]| {
            headers
                .split(|byte| *byte == b'\n')
                .find(|line| line.starts_with(name))
        };
        let mut commit = format!("tree {tree}\nparent {parent}\n").into_bytes();
        commit.extend(header(b"author ").unwrap_or_default());
        commit.extend(format!("\ncommitter {}", committer.trim()).into_bytes());
        if let Some(encoding) = header(b"encoding ") {
            commit.push(b'\n');
            commit.extend(encoding);
        }
        commit.extend(message);
        let file = self.work.join("commit");
        fs::write(&file, commit).map_err(at(&file))?;
        let args = ["hash-object", "-t", "commit", "-w", "--no-filters", "--"];
        let args: Vec<&OsStr> = args
            .iter()
            .map(OsStr::new)
            .chain([file.as_os_str()])
            .collect();
        Ok(self.text(&args)?)
    }

    /// Makes [`WORK`] anew, as the git directory of a worktree at `tip` with
    /// the settings the checkout has of its own.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::File`] when it cannot be made.
    fn make_work(&self, tip: &str) -> Result<(), LandError> {
        self.clear()?;
        for folder in [OLD, KEPT] {
            let folder = self.work.join(folder);
            fs::create_dir_all(&folder).map_err(at(&folder))?;
        }
        self.make_git_dir(&self.work, tip)?;
        // A repeat needs these to call git.
        let info = self.work.join("info");
        for name in ["HEAD", "commondir", "config.worktree"] {
            let file = self.work.join(name);
            if_there(&file, sync(&file))?;
        }
        let sparse = info.join("sparse-checkout");
        if_there(&sparse, sync(&sparse))?;
        sync_names(&info).map_err(at(&info))
    }

    /// Makes the folder `made` a git directory at `tip` with the settings the
    /// checkout has of its own, and no index.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::File`] when it cannot be made.
    fn make_git_dir(&self, made: &Path, tip: &str) -> Result<(), LandError> {
        let info = made.join("info");
        fs::create_dir_all(&info).map_err(at(&info))?;
        let common = self.common_dir.as_os_str().as_encoded_bytes();
        for (name, bytes) in [("HEAD", tip.as_bytes()), ("commondir", common)] {
            let file = made.join(name);
            fs::write(&file, bytes).map_err(at(&file))?;
        }
        let sparse: PathBuf = ["info", "sparse-checkout"].iter().collect();
        for name in [Path::new("config.worktree"), &sparse] {
            let own = self.git_dir.join(name);
            if metadata(&own).map_err(at(&own))?.is_some() {
                fs::copy(&own, made.join(name)).map_err(at(&own))?;
            }
        }
        Ok(())
    }

    /// Copies the index of the checkout into [`WORK`].
    ///
    /// # Errors
    ///
    /// Returns [`LandError::File`] when it cannot be copied.
    fn copy_index(&self) -> Result<(), LandError> {
        let own = self.git_dir.join("index");
        let copied = self.work.join("index");
        remove_file(&copied)?;
        // The index can lean on a shared one beside it.
        for beside in fs::read_dir(&self.git_dir).map_err(at(&self.git_dir))? {
            let beside = beside.map_err(at(&self.git_dir))?;
            let name = beside.file_name();
            if name.as_encoded_bytes().starts_with(b"sharedindex.") {
                fs::copy(beside.path(), self.work.join(name)).map_err(at(&beside.path()))?;
            }
        }
        // git takes a file as old as the index for one that may have changed
        // since. With the time of the copy an edit could go unseen.
        let written = fs::metadata(&own)
            .and_then(|found| found.modified())
            .map_err(at(&own))?;
        fs::copy(&own, &copied)
            .and_then(|_| File::options().write(true).open(&copied))
            .and_then(|file| file.set_modified(written))
            .map_err(at(&own))
    }

    /// Returns the paths in which `new` differs from `old`.
    ///
    /// # Errors
    ///
    /// As [`Self::printed`].
    fn changes(&self, old: &str, new: &str) -> Result<Vec<Change>, GitError> {
        let args = [
            "diff",
            "--raw",
            "-z",
            "--no-renames",
            "--no-abbrev",
            old,
            new,
        ];
        let printed = self.printed(&args)?;
        let mut fields = printed.split(|byte| *byte == 0);
        let mut changes = Vec::new();
        while let (Some(what), Some(name)) = (fields.next(), fields.next()) {
            // `:<old mode> <new mode> <old hash> <new hash> <status>`
            let what = shown(what);
            let words: Vec<&str> = what.trim_start_matches(':').split(' ').collect();
            let &[old_mode, new_mode, old_oid, new_oid, _] = words.as_slice() else {
                continue;
            };
            let blob = |mode: &str, oid: &str| {
                (mode != "000000").then(|| Blob {
                    mode: mode.to_owned(),
                    oid: oid.to_owned(),
                })
            };
            changes.push(Change {
                name: name.to_vec(),
                path: native(name),
                old: blob(old_mode, old_oid),
                new: blob(new_mode, new_oid),
                absent: false,
            });
        }
        Ok(changes)
    }

    /// Returns the entries of the copied index for `changes`, by path.
    ///
    /// # Errors
    ///
    /// As [`Self::printed`].
    fn indexed(&self, changes: &[Change]) -> Result<BTreeMap<Vec<u8>, Indexed>, GitError> {
        let args = ["ls-files", "-v", "--stage", "-z", "--"];
        let printed = self.each(self.main, &args, &names(changes))?;
        // `<tag> <mode> <hash> <stage>\t<path>`
        Ok(printed
            .split(|byte| *byte == 0)
            .filter_map(|line| {
                let tab = line.iter().position(|byte| *byte == b'\t')?;
                let what = shown(&line[..tab]);
                let mut words = what.split(' ');
                let (tag, mode, oid) = (words.next()?, words.next()?, words.next()?);
                let entry = Indexed {
                    skipped: tag.eq_ignore_ascii_case("s"),
                    watched: tag == "H",
                    blob: Blob {
                        mode: mode.to_owned(),
                        oid: oid.to_owned(),
                    },
                };
                Some((line[tab + 1..].to_vec(), entry))
            })
            .collect())
    }

    /// Returns the paths of `changes` a sparse checkout leaves out: by their
    /// entry of `indexed`, and by the patterns of the checkout for a path the
    /// landing adds, which has none.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::File`] when [`RULES`] cannot be made, and as
    /// [`Self::printed`].
    fn left_out(
        &self,
        changes: &[Change],
        indexed: &BTreeMap<Vec<u8>, Indexed>,
    ) -> Result<BTreeSet<Vec<u8>>, LandError> {
        let mut left_out: BTreeSet<Vec<u8>> = indexed
            .iter()
            .filter(|(_, entry)| entry.skipped)
            .map(|(name, _)| name.clone())
            .collect();
        let added: Vec<OsString> = changes
            .iter()
            .filter(|change| change.old.is_none() && !indexed.contains_key(&change.name))
            .filter_map(Change::entry)
            .collect();
        if added.is_empty() {
            return Ok(left_out);
        }
        let sparse = self.call(&["config", "--type=bool", "--get", "core.sparseCheckout"])?;
        if sparse.stdout.trim_ascii() != b"true" {
            return Ok(left_out);
        }
        // git applies the patterns to a whole index only, so the added paths
        // get one of their own, and a folder in place of the checkout.
        let rules = self.work.join(RULES);
        remove_folder(&rules)?;
        let files = rules.join("files");
        fs::create_dir_all(&files).map_err(at(&files))?;
        self.make_git_dir(&rules, &self.tip()?)?;
        for some in added.chunks(PATHS_PER_CALL) {
            let mut call = Self::within(&rules, &files, &["update-index", "--add"]);
            for entry in some {
                call.push("--cacheinfo".into());
                call.push(entry.clone());
            }
            self.printed(&call)?;
        }
        let tree = self.text(&Self::within(&rules, &files, &["write-tree"]))?;
        let read = ["read-tree", "--reset", "-u", &tree];
        self.printed(&Self::within(&rules, &files, &read))?;
        let listed = self.printed(&Self::within(&rules, &files, &["ls-files", "-t", "-z"]))?;
        left_out.extend(
            listed
                .split(|byte| *byte == 0)
                .filter_map(|line| line.strip_prefix(b"S "))
                .map(<[u8]>::to_vec),
        );
        Ok(left_out)
    }

    /// Marks those of `changes` whose file a sparse checkout leaves out.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::File`] when a file cannot be looked at, and as
    /// [`Self::printed`].
    fn mark_absent(&self, changes: &mut [Change]) -> Result<(), LandError> {
        let left_out = self.left_out(changes, &self.indexed(changes)?)?;
        for change in changes {
            let skipped = left_out.contains(&change.name);
            let here = self.main.join(&change.path);
            // One the landing took was there.
            let kept = self.work.join(KEPT).join(&change.path);
            change.absent = skipped
                && metadata_in(self.main, &change.path)
                    .map_err(at(&here))?
                    .is_none()
                && metadata(&kept).map_err(at(&kept))?.is_none();
        }
        Ok(())
    }

    /// Returns the tracked files whose staged or present content is neither
    /// the one of the commit `tip` nor, for one of `changes`, a version of the
    /// landing. Files of eawf itself count only when they are in `changes`.
    ///
    /// # Errors
    ///
    /// As [`Self::printed`].
    fn foreign(&self, tip: &str, changes: &[Change]) -> Result<Vec<String>, LandError> {
        let known: BTreeSet<&[u8]> = changes.iter().map(|change| &*change.name).collect();
        let listed = |args: &[&str]| self.printed(&self.apart(self.main, args));
        let staged = listed(&["diff", "--cached", "--name-only", "-z", "--no-renames", tip])?;
        let present = listed(&["diff", "--name-only", "-z"])?;
        let split = |printed: &[u8]| -> Vec<Vec<u8>> {
            printed
                .split(|byte| *byte == 0)
                .filter(|name| !name.is_empty())
                .map(<[u8]>::to_vec)
                .collect()
        };
        let mut paths: BTreeSet<Vec<u8>> = split(&staged).into_iter().collect();
        paths.extend(
            split(&present)
                .into_iter()
                .filter(|name| !known.contains(name.as_slice())),
        );
        paths.retain(|name| {
            known.contains(name.as_slice()) || !name.starts_with(Repo::EA_DIR_REL.as_bytes())
        });
        for change in changes {
            if self.state(change, changes)? == State::Other {
                paths.insert(change.name.clone());
            }
        }
        Ok(paths.iter().map(|name| shown(name)).collect())
    }

    /// Returns which version of `change`, one of `changes`, the checkout has,
    /// by [`OLD`] and [`NEW`].
    ///
    /// # Errors
    ///
    /// Returns [`LandError::File`] when a file cannot be read.
    fn state(&self, change: &Change, changes: &[Change]) -> Result<State, LandError> {
        let here = self.main.join(&change.path);
        let read = |folder: &str, path: &Path| {
            entry_in(&self.work.join(folder), path).map_err(at(&self.work.join(folder).join(path)))
        };
        // Below a link or a file nothing of the landing is there. When it is
        // not one of the landing either, somebody put it in place of a folder.
        if let Some(barrier) = barrier(self.main, &change.path).map_err(at(&here))?
            && !changes
                .iter()
                .any(|other| other.path == barrier && (other.had_file() || other.has_file()))
        {
            return Ok(State::Other);
        }
        let present = entry_in(self.main, &change.path).map_err(at(&here))?;
        let old = if change.had_file() {
            read(OLD, &change.path)?
        } else {
            None
        };
        let new = if change.has_file() {
            read(NEW, &change.path)?
        } else {
            None
        };
        // Where case does not count, a file whose name changes in case stands
        // at both names.
        if let Some(twin) = twin(change, changes)
            && present.is_some()
        {
            if change.had_file() {
                // It was taken, and the new one stands there.
                if read(KEPT, &change.path)?.is_some() && present == read(NEW, &twin.path)? {
                    return Ok(State::New);
                }
            } else if read(KEPT, &twin.path)?.is_none() && present == read(OLD, &twin.path)? {
                return Ok(State::Old);
            }
        }
        if present == old {
            return Ok(State::Old);
        }
        if present == new {
            return Ok(State::New);
        }
        if present.is_none() && read(KEPT, &change.path)? == old {
            return Ok(State::Taken);
        }
        Ok(State::Other)
    }

    /// Checks that nothing git does not track stands where `changes` add a
    /// file. git says of the others whether they are clean.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::UntrackedInWay`] naming what does.
    fn refuse_in_way(&self, changes: &[Change]) -> Result<(), LandError> {
        let old: BTreeSet<&Path> = changes
            .iter()
            .filter(|change| change.had_file())
            .map(|change| change.path.as_path())
            .collect();
        let mut paths = BTreeSet::new();
        for change in changes {
            if change.old.is_some() || change.new.is_none() {
                continue;
            }
            let here = self.main.join(&change.path);
            if let Some(barrier) = barrier(self.main, &change.path).map_err(at(&here))? {
                if !old.contains(barrier.as_path()) {
                    paths.insert(barrier);
                }
                continue;
            }
            match metadata(&here).map_err(at(&here))? {
                None => {}
                Some(found) if found.is_dir() => {
                    if change.has_file() {
                        self.strangers(&change.path, &old, &mut paths)?;
                    }
                }
                Some(_) if twin(change, changes).is_some() => {}
                Some(_) => {
                    paths.insert(change.path.clone());
                }
            }
        }
        if paths.is_empty() {
            return Ok(());
        }
        Err(LandError::UntrackedInWay {
            paths: paths.iter().map(|path| shown_native(path)).collect(),
        })
    }

    /// Adds to `found` what the folder `folder` holds that is not in `old` and
    /// so would keep it from being removed.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::File`] when a folder cannot be read.
    fn strangers(
        &self,
        folder: &Path,
        old: &BTreeSet<&Path>,
        found: &mut BTreeSet<PathBuf>,
    ) -> Result<(), LandError> {
        if !old.iter().any(|path| path.starts_with(folder)) {
            found.insert(folder.to_path_buf());
            return Ok(());
        }
        let here = self.main.join(folder);
        for child in fs::read_dir(&here).map_err(at(&here))? {
            let child = child.map_err(at(&here))?;
            let path = folder.join(child.file_name());
            if child.file_type().map_err(at(&here))?.is_dir() {
                self.strangers(&path, old, found)?;
            } else if !old.contains(path.as_path()) {
                found.insert(path);
            }
        }
        Ok(())
    }

    /// Makes [`NEW`] anew with the files `changes` leave in the commit `sha`,
    /// with the line ends and modes git gives them in a checkout.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::File`] when the folder cannot be made, and as
    /// [`Self::printed`].
    fn write_new(&self, sha: &str, changes: &[Change]) -> Result<(), LandError> {
        let new = self.work.join(NEW);
        remove_folder(&new)?;
        fs::create_dir(&new).map_err(at(&new))?;
        remove_file(&self.work.join("index"))?;
        self.printed(&self.apart(&new, &["read-tree", "--no-sparse-checkout", sha]))?;
        let files = names(changes.iter().filter(|change| change.has_file()));
        self.each(&new, &["checkout-index", "--"], &files)?;
        Ok(())
    }

    /// Looks at the locked checkout again, copies the files `changes` replace
    /// into [`OLD`] and says [`READY`]. Returns `false` when the branch is no
    /// longer where `record` starts.
    ///
    /// # Errors
    ///
    /// Returns the refusals of [`land`].
    fn check_locked(&self, record: &Record, changes: &mut [Change]) -> Result<bool, LandError> {
        refuse_branch(self.main, self.branch)?;
        self.refuse_busy()?;
        if self.tip()? != record.onto {
            return Ok(false);
        }
        self.copy_index()?;
        self.mark_absent(changes)?;
        // An edit of a file git was told to pass over counts here.
        let indexed = self.indexed(changes)?;
        let passed_over = names(changes.iter().filter(|change| {
            let entry = indexed.get(&change.name);
            !change.absent && entry.is_some_and(|entry| !entry.watched)
        }));
        for flag in ["--no-assume-unchanged", "--no-skip-worktree"] {
            self.each(self.main, &["update-index", flag, "--"], &passed_over)?;
        }
        // Copied before git compares them: one that is changed in between is
        // either changed for git or not the copy.
        for change in changes.iter().filter(|change| change.had_file()) {
            let here = self.main.join(&change.path);
            let found = metadata_in(self.main, &change.path).map_err(at(&here))?;
            if found.is_some_and(|found| found.is_file() || found.is_symlink()) {
                copy(&here, &self.work.join(OLD).join(&change.path)).map_err(at(&here))?;
            }
        }
        let mut paths = self.foreign(&record.onto, changes)?;
        // `foreign` leaves the changes to their copies, which are of now.
        let present = self.each(
            self.main,
            &["diff", "--name-only", "-z", "--"],
            &names(changes.iter()),
        )?;
        paths.extend(
            present
                .split(|byte| *byte == 0)
                .filter(|name| !name.is_empty())
                .map(shown),
        );
        paths.sort_unstable();
        paths.dedup();
        // An added file that is there is no edit of a tracked one.
        self.refuse_in_way(changes)?;
        if !paths.is_empty() {
            return Err(LandError::Dirty { paths });
        }
        let old = self.work.join(OLD);
        sync_folders(&old, changes).map_err(at(&old))?;
        let ready = self.work.join(READY);
        fs::write(&ready, "")
            .and_then(|()| sync(&ready))
            .and_then(|()| sync_names(&self.work))
            .map_err(at(&ready))?;
        Ok(true)
    }

    /// Changes the files, moves the branch and puts the index in place, from
    /// wherever an earlier call stopped. `None` when the branch moved after
    /// all; the files are then as they were.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::Dirty`] and [`LandError::UntrackedInWay`] for an
    /// edit made meanwhile and [`LandError::File`] for a file that cannot be
    /// changed, each after the files were taken back.
    fn finish(&mut self, record: &Record, changes: &[Change]) -> Result<Option<Landed>, LandError> {
        // A repeat takes the files for done once the branch moved.
        let changed = self
            .change_files(changes)
            .and_then(|()| sync_folders(self.main, changes).map_err(at(self.main)));
        if let Err(error) = changed {
            self.take_back(record, changes, &record.onto)?;
            self.withdraw(record, changes)?;
            return Err(error);
        }
        let moved = self.printed(&[
            "update-ref",
            "--no-deref",
            &format!("refs/heads/{}", self.branch),
            &record.sha,
            &record.onto,
            "-m",
            &format!("{LOCK_LINE}{}", self.task),
        ]);
        if let Err(error) = moved {
            // One that may still run may still move it.
            if matches!(error, GitError::TimedOut { gone: false, .. }) {
                return Err(error.into());
            }
            let tip = self.tip()?;
            if tip != record.sha {
                self.take_back(record, changes, &tip)?;
                self.withdraw(record, changes)?;
                return if tip == record.onto {
                    Err(error.into())
                } else {
                    Ok(None)
                };
            }
        }
        (self.watch)(Step::Branch);
        self.finish_index(record, changes, &record.sha)?;
        (self.watch)(Step::Index);
        self.withdraw(record, changes)?;
        Ok(Some(record.landed()))
    }

    /// Gives each of `changes` its new version in the checkout.
    ///
    /// # Errors
    ///
    /// As [`Self::finish`]; some files may then have their new version.
    fn change_files(&mut self, changes: &[Change]) -> Result<(), LandError> {
        // Files that go make room for those that come.
        let (kept, gone): (Vec<&Change>, Vec<&Change>) =
            changes.iter().partition(|change| change.has_file());
        for change in gone.iter().filter(|change| change.had_file()) {
            match self.state(change, changes)? {
                State::Old => self.take(change)?,
                State::Taken | State::New => {}
                State::Other => return Err(dirty(change)),
            }
            self.prune(&change.path);
            (self.watch)(Step::File);
        }
        let (replaced, added): (Vec<&Change>, Vec<&Change>) =
            kept.into_iter().partition(|change| change.had_file());
        for change in replaced.into_iter().chain(added) {
            match self.state(change, changes)? {
                State::Old if change.had_file() => {
                    self.take(change)?;
                    self.place(change, NEW)?;
                }
                State::Old | State::Taken => self.place(change, NEW)?,
                State::New => {}
                State::Other => return Err(dirty(change)),
            }
            (self.watch)(Step::File);
        }
        for change in gone {
            // git shows a repository of its own that has no folder as deleted.
            // What stands there already is as good.
            if change.new.is_some()
                && !change.absent
                && matches!(barrier(self.main, &change.path), Ok(None))
            {
                let _ = fs::create_dir_all(self.main.join(&change.path));
            }
        }
        Ok(())
    }

    /// Moves the old file of `change` to [`KEPT`].
    ///
    /// # Errors
    ///
    /// Returns [`LandError::Dirty`] when it is not the old one after all, with
    /// the file back in its place, and [`LandError::File`] when it cannot be
    /// moved.
    fn take(&self, change: &Change) -> Result<(), LandError> {
        if self.move_out(change, KEPT, OLD)? {
            return Ok(());
        }
        Err(dirty(change))
    }

    /// Moves the file of `change` to the folder `to` of [`WORK`] and returns
    /// whether it is the version in the folder `version`. Any other is put
    /// back, unless a newer one stands there by then, which [`Self::rescue`]
    /// then finds, and what is below a
    /// [`barrier`] is none of the checkout and stays.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::File`] when it cannot be moved or read.
    fn move_out(&self, change: &Change, to: &str, version: &str) -> Result<bool, LandError> {
        let here = self.main.join(&change.path);
        let moved = self.work.join(to).join(&change.path);
        let expected = self.work.join(version).join(&change.path);
        let behind = || barrier(self.main, &change.path).map(|barrier| barrier.is_some());
        if behind().map_err(at(&here))? {
            return Ok(false);
        }
        make_parents(&moved)
            .and_then(|()| fs::rename(&here, &moved))
            .map_err(at(&here))?;
        // A folder can have become a link just before the move.
        let same = entry(&moved)
            .and_then(|found| Ok(found.is_some() && found == entry(&expected)? && !behind()?));
        if matches!(same, Ok(true)) {
            return Ok(true);
        }
        match put(&moved, &here) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => {
                return Err(at(&here)(error));
            }
            Ok(()) | Err(_) => {}
        }
        same.map_err(at(&here))
    }

    /// Puts the version of `change` in the folder `version` of [`WORK`] at its
    /// place in the checkout, whole and only if nothing is there. On a file
    /// system without hard links a file made there between the look and the
    /// move is overwritten, as [`put`] says.
    ///
    /// # Errors
    ///
    /// Returns [`LandError::UntrackedInWay`] when something is, or stands above
    /// it where a folder goes, and [`LandError::File`] when it cannot be
    /// written.
    fn place(&self, change: &Change, version: &str) -> Result<(), LandError> {
        let from = self.work.join(version).join(&change.path);
        let here = self.main.join(&change.path);
        if let Some(barrier) = barrier(self.main, &change.path).map_err(at(&here))? {
            return Err(LandError::UntrackedInWay {
                paths: vec![shown_native(&barrier)],
            });
        }
        let placed = fs::symlink_metadata(&from).and_then(|found| {
            if found.is_symlink() {
                return make_parents(&here).and_then(|()| copy_link(&from, &here));
            }
            // A copy, so that a later edit of the file is not one of `from`.
            let staged = self.work.join("staged");
            // One a stopped landing left may be a file nobody may write.
            if metadata(&staged)?.is_some() {
                fs::remove_file(&staged)?;
            }
            copy(&from, &staged)?;
            put(&staged, &here)
        });
        match placed {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                Err(LandError::UntrackedInWay {
                    paths: vec![change.shown()],
                })
            }
            placed => placed.map_err(at(&here)),
        }
    }

    /// Removes the folders above `path` that are empty now. A link to a folder
    /// is none, though Windows would remove it like one.
    fn prune(&self, path: &Path) {
        for folder in path.ancestors().skip(1) {
            let is_folder = !folder.as_os_str().is_empty()
                && matches!(metadata_in(self.main, folder), Ok(Some(found)) if found.is_dir());
            if !is_folder || fs::remove_dir(self.main.join(folder)).is_err() {
                return;
            }
        }
    }

    /// Gives each of `changes` that has its new version in the checkout the
    /// old one again, as the branch at `tip` does not have the landing. A file
    /// with another content is somebody else's and stays, and so does one that
    /// `tip` changed since `record` began.
    ///
    /// # Errors
    ///
    /// As [`Self::rescue`], and [`LandError::File`] when a file cannot be
    /// changed; the next call goes on from there.
    fn take_back(&self, record: &Record, changes: &[Change], tip: &str) -> Result<(), LandError> {
        self.rescue(changes)?;
        remove_folder(&self.work.join(UNDONE))?;
        let moved: BTreeSet<Vec<u8>> = self
            .changes(&record.onto, tip)?
            .into_iter()
            .map(|change| change.name)
            .collect();
        // Files that came make room for those that went.
        let (had, added): (Vec<&Change>, Vec<&Change>) = changes
            .iter()
            .filter(|change| !moved.contains(&change.name))
            .partition(|change| change.had_file());
        for change in added.into_iter().chain(had) {
            let state = self.state(change, changes)?;
            let mut free = state == State::Taken;
            if state == State::New {
                let kept = self.work.join(KEPT);
                // Without a new version the file is gone, by the landing or by
                // somebody else.
                free = if change.has_file() {
                    self.move_out(change, UNDONE, NEW)?
                } else {
                    entry_in(&kept, &change.path).map_err(at(&kept))?.is_some()
                };
            }
            if !free {
                continue;
            }
            if !change.had_file() {
                self.prune(&change.path);
                continue;
            }
            match self.place(change, OLD) {
                // Somebody was faster, and theirs stays.
                Err(LandError::UntrackedInWay { .. }) => {}
                placed => placed?,
            }
        }
        sync_folders(self.main, changes).map_err(at(self.main))
    }

    /// Gives the index of the checkout the new version of each of `changes`
    /// that still has the old one there and the new one in `tip`, and leaves
    /// every other entry as it is.
    ///
    /// # Errors
    ///
    /// Returns [`LandError`] when git fails or the index cannot be put in
    /// place; the next call goes on from there.
    fn finish_index(
        &self,
        record: &Record,
        changes: &[Change],
        tip: &str,
    ) -> Result<(), LandError> {
        // git syncs the file of the branch and not its name.
        let file = self.common_dir.join("refs/heads").join(self.branch);
        if let Some(folder) = file.parent() {
            if_there(folder, sync_names(folder))?;
        }
        self.take_lock()?;
        self.copy_index()?;
        let moved: BTreeSet<Vec<u8>> = self
            .changes(&record.sha, tip)?
            .into_iter()
            .map(|change| change.name)
            .collect();
        let indexed = self.indexed(changes)?;
        let open: Vec<&Change> = changes
            .iter()
            .filter(|change| {
                let entry = indexed.get(&change.name).map(|entry| &entry.blob);
                entry == change.old.as_ref() && !moved.contains(&change.name)
            })
            .collect();
        if open.is_empty() {
            return Ok(());
        }
        let update = |args: &[&str], more: &[OsString]| self.each(self.main, args, more);
        let gone = open.iter().filter(|change| change.new.is_none()).copied();
        update(&["update-index", "--force-remove", "--"], &names(gone))?;
        let entries: Vec<OsString> = open.iter().filter_map(|change| change.entry()).collect();
        for some in entries.chunks(PATHS_PER_CALL) {
            let mut call = self.apart(self.main, &["update-index", "--add", "--replace"]);
            for entry in some {
                call.push("--cacheinfo".into());
                call.push(entry.clone());
            }
            self.printed(&call)?;
        }
        let left_out = self.left_out(changes, &indexed)?;
        let mut skipped = Vec::new();
        for change in open.iter().filter(|change| change.new.is_some()) {
            if left_out.contains(&change.name)
                && metadata_in(self.main, &change.path)
                    .map_err(at(&self.main.join(&change.path)))?
                    .is_none()
            {
                skipped.push(os_name(&change.name));
            }
        }
        update(&["update-index", "--skip-worktree", "--"], &skipped)?;
        let refresh = self.apart(self.main, &["update-index", "-q", "--refresh"]);
        let refreshed = self.call(&refresh)?;
        // git exits 1 when a file is not what its entry says, as an edit made
        // since is not.
        if !matches!(refreshed.status.code(), Some(0 | 1)) {
            return Err(run::failed(&refresh, &run::decoded(&refreshed)).into());
        }
        let own = self.git_dir.join("index");
        let made = self.work.join("index");
        sync(&made)
            .and_then(|()| replace::put_in_place(&made, &own))
            .and_then(|()| sync_names(&self.git_dir))
            .map_err(at(&own))
    }
}

/// What picking a commit gives.
enum Pick {
    /// The tree.
    Tree(String),
    /// The files in conflict.
    Conflict(Vec<String>),
}

/// Returns the paths of `changes` as arguments of git.
fn names<'a>(changes: impl IntoIterator<Item = &'a Change>) -> Vec<OsString> {
    changes
        .into_iter()
        .map(|change| os_name(&change.name))
        .collect()
}

/// Returns the file `changes` remove for a `change` that adds one, or add for
/// one that removes one, when the two names differ in case alone.
fn twin<'a>(change: &Change, changes: &'a [Change]) -> Option<&'a Change> {
    let folded = |change: &Change| change.shown().to_lowercase();
    changes.iter().find(|other| {
        change.had_file() != change.has_file()
            && change.had_file() == other.has_file()
            && change.has_file() == other.had_file()
            && folded(other) == folded(change)
    })
}

/// The path `path` as git writes it, for a message.
fn shown_native(path: &Path) -> String {
    path.iter()
        .map(OsStr::to_string_lossy)
        .collect::<Vec<_>>()
        .join("/")
}

fn dirty(change: &Change) -> LandError {
    LandError::Dirty {
        paths: vec![change.shown()],
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::fs;
    use std::panic::{self, AssertUnwindSafe};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use eawf_layout::Repo;
    use eawf_model::keys::TaskKey;

    use super::{LandError, Landed, NEW, Step, WORK, land, land_watched, named, open, version};

    type TestResult = Result<(), Box<dyn Error>>;

    const BRANCH: &str = "feature/x";

    /// The test's own git, with the user's configuration left out.
    fn git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            let why = String::from_utf8_lossy(&output.stderr).into_owned();
            return Err(format!("git {} failed: {why}", args.join(" ")).into());
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    /// An operator's checkout on [`BRANCH`] and the worktree of a Task.
    struct Fixture {
        _root: tempfile::TempDir,
        main: PathBuf,
        tree: PathBuf,
        task: TaskKey,
        base: String,
    }

    impl Fixture {
        fn new() -> Result<Self, Box<dyn Error>> {
            let root = tempfile::tempdir()?;
            // git cannot add a linked worktree under a Windows `\\?\` path.
            let folder = Repo::without_verbatim_prefix(fs::canonicalize(root.path())?);
            let main = folder.join("main");
            fs::create_dir(&main)?;
            git(&main, &["init", "--quiet", "--initial-branch", BRANCH])?;
            for (key, value) in [
                ("user.name", "eawf fixture"),
                ("user.email", ""),
                ("core.autocrlf", "false"),
            ] {
                git(&main, &["config", key, value])?;
            }
            for name in ["one", "two", "gone", "own"] {
                write(&main, name, &lines(name, &[]))?;
            }
            write(&main, "folder/deep", "deep\n")?;
            commit(&main, "start")?;
            let tree = folder.join("task");
            let tree_arg = tree.to_string_lossy().into_owned();
            git(
                &main,
                &["worktree", "add", "--quiet", "-b", "task", &tree_arg],
            )?;
            Ok(Self {
                _root: root,
                base: head(&main)?,
                main,
                tree,
                task: "ABC-0001".parse()?,
            })
        }

        /// A fixture whose Task made one commit that changes `one` and `two`,
        /// adds `new/file` and removes `gone`, while the operator changed
        /// another line of `one` and `own`.
        fn moved() -> Result<Self, Box<dyn Error>> {
            let made = Self::new()?;
            write(&made.tree, "one", &lines("one", &[9]))?;
            write(&made.tree, "two", &lines("two", &[1]))?;
            write(&made.tree, "new/file", "new\n")?;
            fs::remove_file(made.tree.join("gone"))?;
            made.task_commit("feat: work of the Task")?;
            write(&made.main, "one", &lines("one", &[1]))?;
            write(&made.main, "own", &lines("own", &[1]))?;
            commit(&made.main, "work of the operator")?;
            Ok(made)
        }

        fn task_commit(&self, subject: &str) -> TestResult {
            git(&self.tree, &["add", "--all"])?;
            let trailer = format!("Batch: BAT-0001\nTask: {}", self.task);
            git(
                &self.tree,
                &[
                    "-c",
                    "user.name=A Worker",
                    "commit",
                    "--quiet",
                    "--date=2020-02-03T04:05:06+0700",
                    "-m",
                    subject,
                    "-m",
                    "A body,\n  with its own  spaces.",
                    "-m",
                    &trailer,
                ],
            )?;
            Ok(())
        }

        /// Starts the Task anew from what the branch has now.
        fn restart(&mut self) -> TestResult {
            git(&self.tree, &["reset", "--quiet", "--hard", BRANCH])?;
            self.base = head(&self.main)?;
            Ok(())
        }

        /// A path beside the checkout.
        #[cfg(unix)]
        fn outside(&self) -> PathBuf {
            self.main.with_file_name("outside")
        }

        fn land(&self) -> Result<Landed, LandError> {
            land(&self.main, BRANCH, &self.task, "task", &self.base)
        }

        fn watched(&self, watch: &mut dyn FnMut(Step)) -> Result<Landed, LandError> {
            let range = ("task", self.base.as_str());
            land_watched(&self.main, BRANCH, &self.task, range, watch)
        }

        /// Lands until the step number `stop`, where the landing ends as if
        /// its process was killed. Returns that step, or `None` when the
        /// landing took fewer.
        fn stopped(&self, stop: usize) -> Result<Option<Step>, Box<dyn Error>> {
            let mut steps = 0;
            let mut last = None;
            let ended = panic::catch_unwind(AssertUnwindSafe(|| {
                self.watched(&mut |step| {
                    if steps == stop {
                        last = Some(step);
                        panic::resume_unwind(Box::new(()));
                    }
                    steps += 1;
                })
            }));
            if let Ok(landed) = ended {
                landed?;
            }
            Ok(last)
        }

        /// Everything a refused landing must leave as it was.
        fn state(&self) -> Result<impl PartialEq + std::fmt::Debug, Box<dyn Error>> {
            let index = fs::read(self.main.join(".git/index"))?;
            let refs = git(&self.main, &["for-each-ref"])?;
            let head = fs::read_to_string(self.main.join(".git/HEAD"))?;
            let lock = fs::read(self.main.join(".git/index.lock")).ok();
            let work = self.main.join(".git").join(WORK).exists();
            Ok((files(&self.main)?, index, refs, head, lock, work))
        }

        /// Checks that the checkout is wholly at the tip and that nothing of
        /// a landing is left.
        fn assert_landed(&self) -> TestResult {
            let main = &self.main;
            assert_eq!(git(main, &["write-tree"])?, tree(main, "HEAD")?);
            assert_eq!(
                git(main, &["diff-files", "--name-only"])?,
                "",
                "the index knows the files"
            );
            assert_eq!(git(main, &["status", "--porcelain=v1"])?, "");
            self.assert_nothing_left()
        }

        fn assert_nothing_left(&self) -> TestResult {
            assert_eq!(git(&self.main, &["for-each-ref", "refs/eawf"])?, "");
            assert!(!self.main.join(".git/index.lock").exists(), "a lock");
            assert!(!self.main.join(".git").join(WORK).exists(), "a folder");
            Ok(())
        }

        /// How many commits of the branch have the Task's trailer.
        fn landings(&self) -> Result<usize, Box<dyn Error>> {
            let grep = format!("--grep=^Task: {}$", self.task);
            let found = git(&self.main, &["log", "--format=%H", &grep])?;
            Ok(found.lines().count())
        }
    }

    /// Ten lines, those numbered in `changed` with another text.
    fn lines(name: &str, changed: &[usize]) -> String {
        (0..10)
            .map(|line| {
                let mark = if changed.contains(&line) { "new " } else { "" };
                format!("{mark}{name} {line}\n")
            })
            .collect()
    }

    fn write(dir: &Path, name: &str, text: &str) -> TestResult {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().ok_or("no parent")?)?;
        Ok(fs::write(path, text)?)
    }

    fn read(dir: &Path, name: &str) -> Result<String, Box<dyn Error>> {
        Ok(fs::read_to_string(dir.join(name))?)
    }

    fn commit(dir: &Path, subject: &str) -> TestResult {
        git(dir, &["add", "--all"])?;
        git(dir, &["commit", "--quiet", "-m", subject]).map(drop)
    }

    fn head(dir: &Path) -> Result<String, Box<dyn Error>> {
        Ok(git(dir, &["rev-parse", "HEAD"])?.trim().to_owned())
    }

    fn tree(dir: &Path, name: &str) -> Result<String, Box<dyn Error>> {
        git(dir, &["rev-parse", &format!("{name}^{{tree}}")])
    }

    /// The content of every file below `dir` but those of git.
    fn files(dir: &Path) -> Result<BTreeMap<PathBuf, Vec<u8>>, Box<dyn Error>> {
        let mut found = BTreeMap::new();
        for child in fs::read_dir(dir)? {
            let path = child?.path();
            if path.ends_with(".git") {
                continue;
            }
            if fs::symlink_metadata(&path)?.is_dir() {
                found.extend(files(&path)?);
            } else {
                let content = fs::read(&path).unwrap_or_default();
                found.insert(path, content);
            }
        }
        Ok(found)
    }

    /// The code and the paths of a refusal.
    fn refusal(landed: Result<Landed, LandError>) -> (&'static str, Vec<String>) {
        let Err(error) = landed else {
            return ("landed", Vec::new());
        };
        let code = error.code();
        let paths = match error {
            LandError::Dirty { paths }
            | LandError::UntrackedInWay { paths }
            | LandError::Conflict { paths, .. } => paths,
            LandError::GitTooOld { .. }
            | LandError::BranchMismatch { .. }
            | LandError::Busy { .. }
            | LandError::MergeCommit { .. }
            | LandError::Raced { .. }
            | LandError::File { .. }
            | LandError::Unfinished { .. }
            | LandError::Git(_) => vec![error.to_string()],
        };
        (code, paths)
    }

    #[test]
    fn land_pick_keeps_author_message_and_trailers_of_one_and_three_commits() -> TestResult {
        for count in [1, 3] {
            let made = Fixture::moved()?;
            for number in 1..count {
                write(&made.tree, &format!("more {number}"), "more\n")?;
                made.task_commit(&format!("feat: more {number}"))?;
            }
            let onto = head(&made.main)?;
            let moves = git(&made.main, &["reflog", "show", BRANCH])?
                .lines()
                .count();

            let landed = made.land()?;

            assert_eq!(landed.sha, head(&made.main)?);
            assert_eq!(landed.source, head(&made.tree)?);
            assert_eq!(landed.onto, onto);
            let format = "--format=%an|%ae|%ad|%B";
            let own = git(&made.tree, &["log", format, &format!("{}..", made.base)])?;
            assert_eq!(
                git(&made.main, &["log", format, &format!("{onto}..")])?,
                own
            );
            assert!(own.contains("A Worker||Mon Feb 3 04:05:06 2020 +0700|"));
            assert_eq!(made.landings()?, count);
            assert_eq!(read(&made.main, "one")?, lines("one", &[1, 9]));
            assert_eq!(read(&made.main, "new/file")?, "new\n");
            assert!(!made.main.join("gone").exists());
            let moved = git(&made.main, &["reflog", "show", BRANCH])?;
            assert_eq!(moved.lines().count(), moves + 1, "{moved}");
            made.assert_landed()?;
        }
        Ok(())
    }

    /// Makes the Task branch end in a commit of its present tree that has the
    /// header lines `headers` after its parent, and `message`.
    fn raw_commit(made: &Fixture, headers: &[&[u8]], message: &[u8], check: &str) -> TestResult {
        let mut raw =
            format!("tree {}parent {}\n", tree(&made.tree, "HEAD")?, made.base).into_bytes();
        for header in headers {
            raw.extend(*header);
            raw.push(b'\n');
        }
        raw.push(b'\n');
        raw.extend(message);
        let file = made.tree.with_file_name("raw");
        fs::write(&file, raw)?;
        let file = file.to_string_lossy().into_owned();
        let sha = git(
            &made.tree,
            &["hash-object", "-t", "commit", "-w", check, &file],
        )?;
        git(&made.tree, &["reset", "--quiet", "--hard", sha.trim()]).map(drop)
    }

    #[test]
    fn land_pick_keeps_author_and_message_bytes_and_drops_signatures() -> TestResult {
        let utf8: &[u8] = "author J\u{f6}rg \u{141}uk <> 1580677506 +0545".as_bytes();
        let latin: &[u8] = b"author J\xf6rg <> 1580677506 -0330";
        let encoding: &[u8] = b"encoding ISO-8859-1";
        type Case<'a> = (&'a [u8], Option<&'a [u8]>, &'a [u8]);
        let cases: [Case<'_>; 2] = [
            (utf8, None, "feat: \u{f6}\n\nTask: ABC-0001".as_bytes()),
            (latin, Some(encoding), b"feat: \xf6\n\nTask: ABC-0001"),
        ];
        for (author, encoding, message) in cases {
            let made = Fixture::moved()?;
            let mut headers = vec![author, b"committer Somebody <> 1580677507 +0000".as_slice()];
            headers.extend(encoding);
            headers.extend([
                b"gpgsig first line\n second line".as_slice(),
                b"gpgsig-sha256 first line\n second line",
                b"mergetag object of a tag\n type commit",
            ]);
            raw_commit(&made, &headers, message, "--no-filters")?;
            let onto = head(&made.main)?;
            let started = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs();

            let landed = made.land()?;

            // As bytes, since one of them is not UTF-8.
            let raw = Command::new("git")
                .arg("-C")
                .arg(&made.main)
                .args(["cat-file", "commit", &landed.sha])
                .output()?
                .stdout;
            let end = raw
                .windows(2)
                .position(|two| two == b"\n\n")
                .ok_or("no message")?;
            assert_eq!(&raw[end + 2..], message);
            let lines: Vec<&[u8]> = raw[..end].split(|byte| *byte == b'\n').collect();
            let of_tree = format!("tree {}", tree(&made.main, "HEAD")?.trim());
            let of_parent = format!("parent {onto}");
            assert_eq!(
                lines[..3],
                [of_tree.as_bytes(), of_parent.as_bytes(), author]
            );
            let committer = String::from_utf8(lines[3].to_vec())?;
            let time = committer
                .strip_prefix("committer eawf fixture <> ")
                .and_then(|time| time.split(' ').next())
                .ok_or("another committer")?;
            assert!(time.parse::<u64>()? >= started, "{committer}");
            assert_eq!(lines[4..], *encoding.as_slice());
            git(
                &made.main,
                &["fsck", "--strict", "--no-dangling", &landed.sha],
            )?;
            made.assert_landed()?;
        }
        Ok(())
    }

    #[test]
    fn land_pick_refuses_an_author_git_finds_malformed() -> TestResult {
        let made = Fixture::moved()?;
        let headers = [
            b"author Nobody<> 1580677506 +0000".as_slice(),
            b"committer Somebody <> 1580677507 +0000",
        ];
        raw_commit(&made, &headers, b"feat: work\n", "--literally")?;
        let before = made.state()?;

        assert_eq!(refusal(made.land()).0, "land_git_failed");
        assert_eq!(made.state()?, before);
        Ok(())
    }

    #[test]
    fn land_pick_adds_no_commit_for_a_change_that_is_there() -> TestResult {
        let made = Fixture::new()?;
        write(&made.tree, "one", &lines("one", &[1]))?;
        made.task_commit("feat: first")?;
        write(&made.main, "one", &lines("one", &[1]))?;
        commit(&made.main, "the same by the operator")?;
        let tip = head(&made.main)?;

        let landed = made.land()?;

        assert_eq!((&landed.sha, &landed.onto), (&tip, &tip));
        assert_eq!(head(&made.main)?, tip);

        write(&made.tree, "two", &lines("two", &[1]))?;
        made.task_commit("feat: second")?;
        let landed = made.land()?;

        assert_eq!(landed.onto, tip);
        assert_eq!(made.landings()?, 1);
        made.assert_landed()
    }

    #[test]
    fn land_pick_leaves_out_what_landed_before() -> TestResult {
        let made = Fixture::moved()?;
        let first = made.land()?;
        // The operator undoes a part of it, which stays undone.
        write(&made.main, "two", &lines("two", &[]))?;
        commit(&made.main, "undo a part")?;
        let tip = head(&made.main)?;

        assert_eq!(made.land()?, first);
        assert_eq!(head(&made.main)?, tip);

        write(&made.tree, "more", "more\n")?;
        made.task_commit("feat: more")?;
        let landed = made.land()?;

        assert_eq!(landed.onto, tip);
        assert_eq!(made.landings()?, 2);
        assert_eq!(read(&made.main, "two")?, lines("two", &[]));
        made.assert_landed()
    }

    #[test]
    fn land_pick_names_the_paths_of_a_conflict_and_moves_nothing() -> TestResult {
        let made = Fixture::moved()?;
        write(&made.tree, "own", &lines("own", &[0, 1, 2]))?;
        write(&made.tree, "folder/deep", "other\n")?;
        made.task_commit("feat: in conflict")?;
        write(&made.main, "folder/deep", "operator\n")?;
        commit(&made.main, "deep")?;
        let before = made.state()?;

        let refused = refusal(made.land());

        assert_eq!(
            refused,
            (
                "land_conflict",
                vec!["folder/deep".to_owned(), "own".to_owned()]
            )
        );
        assert_eq!(made.state()?, before);
        Ok(())
    }

    #[test]
    fn land_pick_refuses_a_merge_commit() -> TestResult {
        let made = Fixture::moved()?;
        git(
            &made.tree,
            &["merge", "--quiet", "--no-edit", "--no-ff", BRANCH],
        )?;
        let before = made.state()?;

        assert_eq!(refusal(made.land()).0, "land_merge_commit");
        assert_eq!(made.state()?, before);
        Ok(())
    }

    #[test]
    fn land_pick_turns_files_into_folders_and_changes_the_case_of_a_name() -> TestResult {
        let made = Fixture::new()?;
        fs::remove_file(made.tree.join("two"))?;
        write(&made.tree, "two/inside", "inside\n")?;
        fs::remove_dir_all(made.tree.join("folder"))?;
        write(&made.tree, "folder", "a file\n")?;
        git(&made.tree, &["mv", "one", "ONE"])?;
        made.task_commit("refactor: move files")?;

        made.land()?;

        assert_eq!(read(&made.main, "two/inside")?, "inside\n");
        assert_eq!(read(&made.main, "folder")?, "a file\n");
        assert_eq!(read(&made.main, "ONE")?, lines("one", &[]));
        made.assert_landed()
    }

    #[test]
    fn land_pick_writes_the_line_ends_the_attributes_ask_for() -> TestResult {
        let made = Fixture::new()?;
        write(&made.tree, ".gitattributes", "two text eol=crlf\n")?;
        write(&made.tree, "two", "new\n")?;
        made.task_commit("feat: line ends")?;

        made.land()?;

        assert_eq!(read(&made.main, "two")?, "new\r\n");
        made.assert_landed()
    }

    #[cfg(unix)]
    #[test]
    fn land_pick_writes_links_and_modes() -> TestResult {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let made = Fixture::new()?;
        fs::set_permissions(made.tree.join("one"), fs::Permissions::from_mode(0o755))?;
        fs::remove_file(made.tree.join("two"))?;
        symlink("one", made.tree.join("two"))?;
        symlink("nowhere", made.tree.join("link"))?;
        made.task_commit("feat: links")?;

        made.land()?;

        let mode = fs::metadata(made.main.join("one"))?.permissions().mode();
        assert_eq!(mode & 0o111, 0o111);
        assert_eq!(fs::read_link(made.main.join("two"))?, Path::new("one"));
        assert_eq!(fs::read_link(made.main.join("link"))?, Path::new("nowhere"));
        made.assert_landed()
    }

    #[test]
    fn land_pick_leaves_out_the_files_a_sparse_checkout_has_not() -> TestResult {
        let made = Fixture::moved()?;
        write(&made.tree, "folder/deep", "deeper\n")?;
        made.task_commit("feat: deeper")?;
        git(
            &made.main,
            &["sparse-checkout", "set", "--no-cone", "/*", "!/folder/"],
        )?;
        git(&made.main, &["update-index", "--split-index"])?;
        assert!(!made.main.join("folder").exists());

        made.land()?;

        assert!(!made.main.join("folder").exists());
        made.assert_landed()?;
        git(&made.main, &["sparse-checkout", "disable"])?;
        assert_eq!(read(&made.main, "folder/deep")?, "deeper\n");
        made.assert_landed()
    }

    /// The landing stops at each of `stops`, which are the steps `expected`.
    fn end_with_one_landing(stops: impl Iterator<Item = usize>, expected: &[Step]) -> TestResult {
        let mut seen = Vec::new();
        for stop in stops {
            let made = Fixture::moved()?;
            let onto = head(&made.main)?;
            let Some(step) = made.stopped(stop)? else {
                break;
            };
            seen.push(step);
            let reference = git(&made.main, &["rev-parse", "refs/eawf/land/abc-0001"])?;
            let locked = made.main.join(".git/index.lock");
            if step == Step::Ref {
                assert!(!locked.exists());
            } else {
                assert_eq!(fs::read_to_string(locked)?, "eawf land ABC-0001\n");
                assert!(commit(&made.main, "beside the landing").is_err());
            }

            let landed = made.land()?;

            assert_eq!(landed.onto, onto, "{step:?}");
            assert_eq!(landed.sha, head(&made.main)?);
            if !matches!(step, Step::Ref | Step::Lock) {
                assert_eq!(landed.sha, reference.trim(), "{step:?}");
            }
            assert_eq!(made.landings()?, 1, "{step:?}");
            made.assert_landed()?;
            assert_eq!(made.land()?, landed, "a further repeat");
        }
        assert_eq!(seen, expected);
        Ok(())
    }

    #[test]
    fn land_repeat_ends_with_one_landing_when_the_first_stopped_early() -> TestResult {
        let expected = [Step::Ref, Step::Lock, Step::File, Step::File];
        end_with_one_landing(0..4, &expected)
    }

    #[test]
    fn land_repeat_ends_with_one_landing_when_the_first_stopped_late() -> TestResult {
        let expected = [Step::File, Step::File, Step::Branch, Step::Index];
        end_with_one_landing(4.., &expected)
    }

    /// The operator writes the file `name` after a stop.
    fn take_back_beside_an_edit_of(name: &str) -> TestResult {
        for stop in 2..=5 {
            let made = Fixture::moved()?;
            let mut before = files(&made.main)?;
            made.stopped(stop)?;
            write(&made.main, name, "an edit\n")?;
            before.insert(made.main.join(name), b"an edit\n".to_vec());

            let refused = refusal(made.land());

            assert_eq!(refused, ("land_checkout_dirty", vec![name.to_owned()]));
            assert_eq!(files(&made.main)?, before, "{name} at {stop}");
            assert_eq!(made.landings()?, 0);
            made.assert_nothing_left()?;

            git(&made.main, &["reset", "--quiet", "--hard"])?;
            git(&made.main, &["clean", "--quiet", "-d", "--force"])?;
            made.land()?;
            assert_eq!(made.landings()?, 1);
            made.assert_landed()?;
        }
        Ok(())
    }

    #[test]
    fn land_repeat_takes_the_landing_back_when_the_operator_edited_a_file_meanwhile() -> TestResult
    {
        take_back_beside_an_edit_of("one")
    }

    #[test]
    fn land_repeat_takes_the_landing_back_when_the_operator_edited_another_file_meanwhile()
    -> TestResult {
        take_back_beside_an_edit_of("two")
    }

    #[test]
    fn land_repeat_takes_the_landing_back_when_the_operator_edited_a_removed_file_meanwhile()
    -> TestResult {
        take_back_beside_an_edit_of("gone")
    }

    #[test]
    fn land_repeat_takes_the_landing_back_when_the_operator_edited_an_added_file_meanwhile()
    -> TestResult {
        take_back_beside_an_edit_of("new/file")
    }

    #[test]
    fn land_repeat_takes_the_landing_back_when_the_operator_edited_a_file_of_their_own_meanwhile()
    -> TestResult {
        take_back_beside_an_edit_of("own")
    }

    /// Leaves the files the landing prepared empty, as a loss of power can.
    fn empty_new(made: &Fixture) -> TestResult {
        let new = made.main.join(".git").join(WORK).join(NEW);
        if new.exists() {
            for file in files(&new)?.keys() {
                fs::remove_file(file)?;
                fs::write(file, "")?;
            }
        }
        Ok(())
    }

    #[test]
    fn land_repeat_lands_whole_files_when_the_prepared_ones_are_empty() -> TestResult {
        for stop in 0..8 {
            let made = Fixture::moved()?;
            let stopped = made.stopped(stop)?;
            empty_new(&made)?;

            made.land()?;

            assert_eq!(made.landings()?, 1, "{stopped:?}");
            made.assert_landed()?;
        }
        Ok(())
    }

    #[test]
    fn land_repeat_takes_the_landing_back_when_the_prepared_files_are_empty() -> TestResult {
        for stop in 2..=5 {
            let made = Fixture::moved()?;
            let mut before = files(&made.main)?;
            made.stopped(stop)?;
            empty_new(&made)?;
            write(&made.main, "own", "an edit\n")?;
            before.insert(made.main.join("own"), b"an edit\n".to_vec());

            let refused = refusal(made.land());

            assert_eq!(refused, ("land_checkout_dirty", vec!["own".to_owned()]));
            assert_eq!(files(&made.main)?, before, "stopped at {stop}");
            made.assert_nothing_left()?;
        }
        Ok(())
    }

    /// A landing that was taken back ended before its folder was removed.
    #[test]
    fn land_repeat_puts_no_file_it_took_back_into_the_checkout() -> TestResult {
        let made = Fixture::moved()?;
        assert_eq!(made.stopped(1)?, Some(Step::Lock));
        let work = made.main.join(".git").join(WORK);
        let undone = work.join("undone/new/file");
        fs::create_dir_all(work.join("undone/new"))?;
        fs::copy(work.join(NEW).join("new/file"), undone)?;
        empty_new(&made)?;

        made.land()?;

        made.assert_landed()
    }

    /// The one moment a file of the checkout is missing.
    #[test]
    fn land_repeat_restores_a_file_that_was_taken_and_not_yet_replaced() -> TestResult {
        for edited in [false, true] {
            let made = Fixture::moved()?;
            git(&made.main, &["update-index", "--skip-worktree", "one"])?;
            let mut before = files(&made.main)?;
            assert_eq!(made.stopped(2)?, Some(Step::File));
            let kept = made.main.join(".git").join(WORK).join("kept");
            fs::rename(made.main.join("one"), kept.join("one"))?;
            if edited {
                write(&made.main, "own", "an edit\n")?;
                before.insert(made.main.join("own"), b"an edit\n".to_vec());

                assert_eq!(refusal(made.land()).0, "land_checkout_dirty");

                assert_eq!(files(&made.main)?, before);
                made.assert_nothing_left()?;
            } else {
                made.land()?;
                assert_eq!(read(&made.main, "one")?, lines("one", &[1, 9]));
                made.assert_landed()?;
            }
        }
        Ok(())
    }

    #[test]
    fn land_repeat_keeps_an_edit_made_after_the_branch_moved() -> TestResult {
        let made = Fixture::moved()?;
        assert_eq!(made.stopped(6)?, Some(Step::Branch));
        write(&made.main, "two", "an edit\n")?;

        let landed = made.land()?;

        assert_eq!(landed.sha, head(&made.main)?);
        assert_eq!(read(&made.main, "two")?, "an edit\n");
        let status = git(&made.main, &["status", "--porcelain=v1"])?;
        assert_eq!(status, " M two\n");
        made.assert_nothing_left()
    }

    #[test]
    fn land_repeat_puts_back_an_edit_made_while_files_are_written() -> TestResult {
        let made = Fixture::moved()?;
        let mut before = files(&made.main)?;
        let mut steps = 0;
        let landed = made.watched(&mut |step| {
            if step == Step::File {
                steps += 1;
                if steps == 2 {
                    let _ = write(&made.main, "two", "an edit\n");
                }
            }
        });

        let refused = refusal(landed);

        assert_eq!(refused, ("land_checkout_dirty", vec!["two".to_owned()]));
        before.insert(made.main.join("two"), b"an edit\n".to_vec());
        assert_eq!(files(&made.main)?, before);
        assert_eq!(made.landings()?, 0);
        made.assert_nothing_left()
    }

    #[test]
    fn land_repeat_refuses_an_edit_made_just_before_or_after_the_lock() -> TestResult {
        for at in [Step::Ref, Step::Lock] {
            let made = Fixture::moved()?;
            let landed = made.watched(&mut |step| {
                if step == at {
                    let _ = write(&made.main, "own", "an edit\n");
                }
            });

            let refused = refusal(landed);

            assert_eq!(refused, ("land_checkout_dirty", vec!["own".to_owned()]));
            assert_eq!(read(&made.main, "own")?, "an edit\n");
            assert_eq!(read(&made.main, "two")?, lines("two", &[]));
            made.assert_nothing_left()?;
        }
        Ok(())
    }

    #[test]
    fn land_repeat_starts_again_from_a_commit_made_before_the_lock() -> TestResult {
        for commits in [1, 4] {
            let made = Fixture::moved()?;
            let mut done = 0;
            let landed = made.watched(&mut |step| {
                if step == Step::Ref && done < commits {
                    done += 1;
                    let _ = write(&made.main, "own", &format!("{done}\n"));
                    let _ = commit(&made.main, "just before the lock");
                }
            });

            assert_eq!(done, commits);
            assert_eq!(read(&made.main, "own")?, format!("{commits}\n"));
            if commits == 1 {
                assert_eq!(landed?.sha, head(&made.main)?);
                let subject = git(&made.main, &["log", "-1", "--format=%s", "HEAD^"])?;
                assert_eq!(subject, "just before the lock\n");
            } else {
                assert_eq!(refusal(landed).0, "land_raced");
                assert_eq!(made.landings()?, 0);
            }
            made.assert_landed()?;
        }
        Ok(())
    }

    #[test]
    fn land_repeat_goes_on_after_the_operator_removed_the_lock_and_committed() -> TestResult {
        for stop in 2..=5 {
            let made = Fixture::moved()?;
            made.stopped(stop)?;
            fs::remove_file(made.main.join(".git/index.lock"))?;
            commit(&made.main, "with half of the landing")?;
            let tip = head(&made.main)?;

            let landed = made.land()?;

            assert_eq!(read(&made.main, "one")?, lines("one", &[1, 9]));
            assert_eq!(read(&made.main, "two")?, lines("two", &[1]));
            git(&made.main, &["merge-base", "--is-ancestor", &tip, "HEAD"])?;
            assert_eq!(landed.sha, head(&made.main)?);
            made.assert_landed()?;
        }
        Ok(())
    }

    fn settle_another_task(stops: std::ops::Range<usize>) -> TestResult {
        for stop in stops {
            let made = Fixture::moved()?;
            made.stopped(stop)?;
            git(&made.tree, &["checkout", "--quiet", "-b", "other"])?;
            git(&made.tree, &["reset", "--quiet", "--hard", &made.base])?;
            write(&made.tree, "folder/deep", "deeper\n")?;
            git(&made.tree, &["add", "--all"])?;
            git(
                &made.tree,
                &["commit", "--quiet", "-m", "other", "-m", "Task: ABC-0002"],
            )?;
            let other: TaskKey = "ABC-0002".parse()?;

            let landed = land(&made.main, BRANCH, &other, "other", &made.base)?;

            assert_eq!(landed.sha, head(&made.main)?);
            assert_eq!(read(&made.main, "folder/deep")?, "deeper\n");
            made.assert_landed()?;
            made.land()?;
            assert_eq!(made.landings()?, 1, "stopped at {stop}");
            made.assert_landed()?;
        }
        Ok(())
    }

    #[test]
    fn land_repeat_settles_the_early_stopped_landing_of_another_task() -> TestResult {
        settle_another_task(0..4)
    }

    #[test]
    fn land_repeat_settles_the_late_stopped_landing_of_another_task() -> TestResult {
        settle_another_task(4..8)
    }

    #[test]
    fn land_refusals_of_the_checkout_change_nothing() -> TestResult {
        type Arrange = fn(&Path) -> TestResult;
        let cases: [(&str, Arrange, &str); 10] = [
            (
                "land_branch_mismatch",
                |main| git(main, &["checkout", "--quiet", "-b", "elsewhere"]).map(drop),
                "the main checkout has elsewhere checked out, not feature/x",
            ),
            (
                "land_branch_mismatch",
                |main| git(main, &["checkout", "--quiet", "--detach"]).map(drop),
                "the main checkout has no branch checked out, not feature/x",
            ),
            (
                "land_checkout_dirty",
                |main| write(main, "own", "an edit\n"),
                "own",
            ),
            (
                "land_checkout_dirty",
                |main| {
                    write(main, "staged", "staged\n")?;
                    git(main, &["add", "staged"]).map(drop)
                },
                "staged",
            ),
            (
                "land_checkout_dirty",
                |main| {
                    git(main, &["update-index", "--assume-unchanged", "two"])?;
                    write(main, "two", "an edit git passes over\n")
                },
                "two",
            ),
            (
                "land_checkout_busy",
                |main| Ok(fs::create_dir(main.join(".git/rebase-merge"))?),
                "the main checkout is busy: rebase-merge is in its git directory",
            ),
            (
                "land_checkout_busy",
                |main| write(main, ".git/index.lock", "of another git"),
                "the main checkout is busy: another git holds its index.lock",
            ),
            (
                "land_untracked_in_way",
                |main| write(main, "new/file", "new\n"),
                "new/file",
            ),
            (
                "land_untracked_in_way",
                |main| write(main, "new", "a file where a folder goes\n"),
                "new",
            ),
            (
                "land_untracked_in_way",
                |main| write(main, "new/file/below", "below\n"),
                "new/file",
            ),
        ];
        for (code, arrange, named) in cases {
            let made = Fixture::moved()?;
            arrange(&made.main)?;
            let before = made.state()?;

            let refused = refusal(made.land());

            assert_eq!(refused, (code, vec![named.to_owned()]));
            assert_eq!(made.state()?, before, "{code} {named}");
        }
        Ok(())
    }

    #[test]
    fn land_refusals_while_another_landing_has_its_turn() -> TestResult {
        let made = Fixture::moved()?;
        let turn = super::take_turn(&made.main.join(".git"))?;
        let before = made.state()?;

        let refused = refusal(made.land());

        assert_eq!(refused.0, "land_checkout_busy");
        assert_eq!(made.state()?, before);
        drop(turn);
        made.land()?;
        made.assert_landed()
    }

    #[test]
    fn land_refusals_leave_out_untracked_files_and_those_of_eawf() -> TestResult {
        let made = Fixture::new()?;
        let state = format!("{}state", Repo::EA_DIR_REL);
        write(&made.main, &state, "one\n")?;
        commit(&made.main, "state")?;
        write(&made.tree, "new/file", "new\n")?;
        made.task_commit("feat: new")?;
        write(&made.main, "new/other", "untracked\n")?;
        write(&made.main, &state, "two\n")?;

        made.land()?;

        let status = git(&made.main, &["status", "--porcelain=v1"])?;
        assert_eq!(status, format!(" M {state}\n?? new/other\n"));
        assert_eq!(read(&made.main, "new/other")?, "untracked\n");
        assert_eq!(read(&made.main, &state)?, "two\n");
        made.assert_nothing_left()
    }

    #[test]
    fn land_refusals_of_an_edited_file_of_eawf_that_the_landing_changes() -> TestResult {
        let made = Fixture::new()?;
        let rules = Repo::RULES_REL;
        write(&made.main, rules, "one\n")?;
        commit(&made.main, "rules")?;
        git(&made.tree, &["reset", "--quiet", "--hard", BRANCH])?;
        write(&made.tree, rules, "two\n")?;
        made.task_commit("feat: rules")?;
        write(&made.main, rules, "an edit\n")?;
        let before = made.state()?;

        let refused = refusal(made.land());

        assert_eq!(refused, ("land_checkout_dirty", vec![rules.to_owned()]));
        assert_eq!(made.state()?, before);
        Ok(())
    }

    #[test]
    fn land_refusals_run_no_hook_filter_or_merge_driver() -> TestResult {
        let made = Fixture::moved()?;
        let ran = made.tree.with_file_name("ran");
        let marking = format!(
            "echo ran >> '{}'; cat",
            ran.display().to_string().replace('\\', "/")
        );
        // Its own file, so that the attributes hold for both sides.
        let attributes = made.main.join(".git/info/attributes");
        fs::create_dir_all(attributes.parent().ok_or("no parent")?)?;
        fs::write(attributes, "* filter=mark merge=mark\n")?;
        for name in [
            "post-index-change",
            "reference-transaction",
            "post-checkout",
        ] {
            let hook = made.main.join(".git/hooks").join(name);
            fs::create_dir_all(hook.parent().ok_or("no parent")?)?;
            fs::write(&hook, format!("#!/bin/sh\n{marking}\n"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
            }
        }
        for key in [
            "filter.mark.clean",
            "filter.mark.smudge",
            "merge.mark.driver",
            "core.fsmonitor",
        ] {
            git(&made.main, &["config", key, &marking])?;
        }

        made.land()?;

        assert!(!ran.exists(), "a program ran");
        assert_eq!(read(&made.main, "one")?, lines("one", &[1, 9]));
        assert_eq!(made.landings()?, 1);
        made.assert_nothing_left()?;
        // They are set up.
        let _ = git(&made.main, &["checkout", "--quiet", "-b", "other"]);
        assert!(ran.exists());
        Ok(())
    }

    #[test]
    fn land_refusals_know_the_first_git_that_can_land() {
        for (printed, expected) in [
            ("git version 2.39.5 (Apple Git-154)\n", Some((2, 39))),
            ("git version 2.40.0.windows.1\n", Some((2, 40))),
            ("git version 3.0\n", Some((3, 0))),
            ("git\n", None),
        ] {
            assert_eq!(version(printed), expected);
        }
        assert!((2, 39) < super::OLDEST_GIT && (2, 40) >= super::OLDEST_GIT);
    }

    #[test]
    fn land_refusals_name_at_most_twenty_paths() {
        let paths: Vec<String> = (0..22).map(|number| number.to_string()).collect();
        assert_eq!(named(&paths[..2]), "0, 1");
        assert!(named(&paths[..20]).ends_with(", 19"));
        assert!(named(&paths).ends_with(", 19 and 2 more"));
    }

    #[test]
    fn land_pick_lands_a_change_that_is_done_again_after_it_was_undone() -> TestResult {
        let made = Fixture::new()?;
        write(&made.tree, "two", &lines("two", &[1]))?;
        made.task_commit("feat: work")?;
        let first = made.land()?;
        write(&made.main, "two", &lines("two", &[]))?;
        commit(&made.main, "undo it")?;
        git(&made.tree, &["reset", "--quiet", "--hard", BRANCH])?;
        write(&made.tree, "two", &lines("two", &[1]))?;
        made.task_commit("feat: work again")?;

        let landed = made.land()?;

        assert_ne!(landed.sha, first.sha);
        assert_eq!(read(&made.main, "two")?, lines("two", &[1]));
        assert_eq!(made.landings()?, 2);
        assert_eq!(made.land()?, landed);
        made.assert_landed()
    }

    /// The Task removes `folder/deep` and puts a link at `folder`, to a folder
    /// of the checkout when `tracked`. The landing stops, and the operator
    /// edits a file of their own when `edited`.
    #[cfg(unix)]
    fn link_a_folder(tracked: bool, edited: bool) -> TestResult {
        for stop in 0.. {
            let mut made = Fixture::new()?;
            let target = if tracked {
                write(&made.main, "other/deep", "deep\n")?;
                commit(&made.main, "other")?;
                made.restart()?;
                PathBuf::from("other")
            } else {
                write(&made.outside(), "deep", "deep\n")?;
                made.outside()
            };
            fs::remove_dir_all(made.tree.join("folder"))?;
            std::os::unix::fs::symlink(&target, made.tree.join("folder"))?;
            made.task_commit("refactor: link the folder")?;
            let Some(step) = made.stopped(stop)? else {
                break;
            };
            let files_done = matches!(step, Step::Branch | Step::Index);
            if edited {
                write(&made.main, "own", "an edit\n")?;
            }

            let landed = refusal(made.land()).0;

            let behind = made.main.join(&target).join("deep");
            assert_eq!(fs::read_to_string(behind)?, "deep\n", "{step:?}");
            let link = fs::read_link(made.main.join("folder")).ok();
            if edited && !files_done {
                assert_eq!(landed, "land_checkout_dirty", "{step:?}");
                assert_eq!(link, None, "{step:?}");
                assert_eq!(read(&made.main, "folder/deep")?, "deep\n");
                made.assert_nothing_left()?;
            } else {
                assert_eq!(landed, "landed", "{step:?}");
                assert_eq!(link, Some(target), "{step:?}");
                if !edited {
                    made.assert_landed()?;
                }
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn land_repeat_keeps_the_files_behind_a_link_to_an_outside_folder() -> TestResult {
        link_a_folder(false, false)
    }

    #[cfg(unix)]
    #[test]
    fn land_repeat_keeps_the_files_behind_a_link_to_an_outside_folder_beside_an_edit() -> TestResult
    {
        link_a_folder(false, true)
    }

    #[cfg(unix)]
    #[test]
    fn land_repeat_keeps_the_files_behind_a_link_to_a_tracked_folder() -> TestResult {
        link_a_folder(true, false)
    }

    #[cfg(unix)]
    #[test]
    fn land_repeat_keeps_the_files_behind_a_link_to_a_tracked_folder_beside_an_edit() -> TestResult
    {
        link_a_folder(true, true)
    }

    /// The checkout tracks the link `current`, which the Task makes a folder.
    #[cfg(unix)]
    fn unlinked(content: &str) -> Result<Fixture, Box<dyn Error>> {
        let mut made = Fixture::new()?;
        write(&made.outside(), "file", "text\n")?;
        for name in ["a1", "a2"] {
            write(&made.main, name, "text\n")?;
        }
        std::os::unix::fs::symlink(made.outside(), made.main.join("current"))?;
        commit(&made.main, "a link")?;
        made.restart()?;
        for name in ["a1", "a2", "current"] {
            fs::remove_file(made.tree.join(name))?;
        }
        write(&made.tree, "current/file", content)?;
        made.task_commit("refactor: a real folder")?;
        Ok(made)
    }

    /// The folder gets the file `content`; the one behind the link is `text`.
    #[cfg(unix)]
    fn replace_a_link(content: &str, stops: impl Iterator<Item = usize>) -> TestResult {
        for stop in stops {
            let made = unlinked(content)?;
            let stopped = made.stopped(stop)?;

            if stopped.is_some() {
                made.land()?;
            }

            assert!(fs::symlink_metadata(made.main.join("current"))?.is_dir());
            assert_eq!(read(&made.main, "current/file")?, content);
            assert_eq!(read(&made.outside(), "file")?, "text\n");
            made.assert_landed()?;
            if stopped.is_none() {
                break;
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn land_pick_makes_a_folder_with_the_same_file_of_a_tracked_link_after_an_early_stop()
    -> TestResult {
        replace_a_link("text\n", 0..4)
    }

    #[cfg(unix)]
    #[test]
    fn land_pick_makes_a_folder_with_the_same_file_of_a_tracked_link_after_a_late_stop()
    -> TestResult {
        replace_a_link("text\n", 4..)
    }

    #[cfg(unix)]
    #[test]
    fn land_pick_makes_a_folder_with_another_file_of_a_tracked_link_after_an_early_stop()
    -> TestResult {
        replace_a_link("other\n", 0..4)
    }

    #[cfg(unix)]
    #[test]
    fn land_pick_makes_a_folder_with_another_file_of_a_tracked_link_after_a_late_stop() -> TestResult
    {
        replace_a_link("other\n", 4..)
    }

    #[cfg(unix)]
    #[test]
    fn land_repeat_takes_nothing_from_behind_a_link_that_still_stands() -> TestResult {
        let made = unlinked("text\n")?;
        let mut done = false;

        let landed = made.watched(&mut |step| {
            if step == Step::File && !done {
                done = true;
                let _ = write(&made.main, "a2", "an edit\n");
            }
        });

        assert_eq!(
            refusal(landed),
            ("land_checkout_dirty", vec!["a2".to_owned()])
        );
        assert_eq!(read(&made.outside(), "file")?, "text\n");
        assert_eq!(fs::read_link(made.main.join("current"))?, made.outside());
        assert_eq!(read(&made.main, "a1")?, "text\n");
        assert_eq!(read(&made.main, "a2")?, "an edit\n");
        made.assert_nothing_left()
    }

    #[cfg(unix)]
    #[test]
    fn land_repeat_writes_nothing_into_a_folder_that_was_moved_and_linked() -> TestResult {
        for stop in 2..=4 {
            let mut made = Fixture::new()?;
            write(&made.main, "a1", "one\n")?;
            commit(&made.main, "a file before the folder")?;
            made.restart()?;
            write(&made.tree, "a1", "two\n")?;
            write(&made.tree, "folder/deep", "deeper\n")?;
            write(&made.tree, "folder/new", "new\n")?;
            made.task_commit("feat: deeper")?;
            made.stopped(stop)?;
            fs::rename(made.main.join("folder"), made.outside())?;
            std::os::unix::fs::symlink(made.outside(), made.main.join("folder"))?;
            let before = files(&made.outside())?;

            let refused = refusal(made.land());

            assert_eq!(refused.0, "land_checkout_dirty", "{stop}");
            assert!(refused.1.contains(&"folder/deep".to_owned()));
            assert_eq!(files(&made.outside())?, before, "{stop}");
            assert_eq!(fs::read_link(made.main.join("folder"))?, made.outside());
            assert_eq!(read(&made.main, "a1")?, "one\n");
            made.assert_nothing_left()?;
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn land_repeat_takes_back_a_file_nobody_may_write() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;
        let made = Fixture::moved()?;
        let one = made.main.join("one");
        fs::set_permissions(&one, fs::Permissions::from_mode(0o444))?;
        assert_eq!(made.stopped(3)?, Some(Step::File));
        assert_eq!(read(&made.main, "one")?, lines("one", &[1, 9]));
        write(&made.main, "own", "an edit\n")?;

        assert_eq!(refusal(made.land()).0, "land_checkout_dirty");

        assert_eq!(read(&made.main, "one")?, lines("one", &[1]));
        assert_eq!(fs::metadata(one)?.permissions().mode() & 0o777, 0o444);
        made.assert_nothing_left()
    }

    #[test]
    fn land_repeat_finishes_a_new_case_of_a_name_with_a_new_content() -> TestResult {
        let made = Fixture::new()?;
        git(&made.tree, &["mv", "one", "ONE"])?;
        write(&made.tree, "ONE", "new\n")?;
        made.task_commit("refactor: another case")?;
        assert_eq!(made.stopped(3)?, Some(Step::File));
        // Where case does not count, this is `ONE` itself.
        write(&made.main, "one", "new\n")?;

        let landed = made.land()?;

        assert_eq!(landed.sha, head(&made.main)?);
        assert_eq!(read(&made.main, "ONE")?, "new\n");
        made.assert_nothing_left()
    }

    #[test]
    fn land_repeat_touches_nothing_when_the_record_cannot_be_read() -> TestResult {
        let made = Fixture::moved()?;
        assert_eq!(made.stopped(3)?, Some(Step::File));
        let work = made.main.join(".git").join(WORK);
        fs::write(work.join("record"), "")?;
        let before = (files(&made.main)?, files(&work)?);

        let refused = refusal(made.land());

        assert_eq!(refused.0, "land_unfinished");
        assert!(refused.1[0].contains(&work.display().to_string()));
        assert_eq!((files(&made.main)?, files(&work)?), before);
        assert!(made.main.join(".git/index.lock").exists());
        Ok(())
    }

    #[test]
    fn land_repeat_finishes_without_the_reference() -> TestResult {
        for stop in 2..=5 {
            let made = Fixture::moved()?;
            made.stopped(stop)?;
            git(&made.main, &["update-ref", "-d", "refs/eawf/land/abc-0001"])?;

            made.land()?;

            assert_eq!(made.landings()?, 1);
            made.assert_landed()?;
        }
        Ok(())
    }

    #[test]
    fn land_repeat_keeps_a_commit_that_moved_the_branch_beside_the_lock() -> TestResult {
        let made = Fixture::moved()?;
        let mut steps = 0;
        let mut beside = String::new();
        let landed = made.watched(&mut |step| {
            steps += usize::from(step == Step::File);
            if steps == 4 && beside.is_empty() {
                let tree = ["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "beside"];
                beside = git(&made.main, &tree).unwrap_or_default().trim().to_owned();
                let branch = format!("refs/heads/{BRANCH}");
                let _ = git(&made.main, &["update-ref", &branch, &beside]);
            }
        })?;

        assert_eq!(landed.onto, beside);
        assert_eq!(landed.sha, head(&made.main)?);
        assert_eq!(made.landings()?, 1);
        made.assert_landed()
    }

    /// An edit between the look at a file and its move.
    #[test]
    fn land_repeat_puts_back_a_file_that_is_not_what_it_was() -> TestResult {
        let made = Fixture::moved()?;
        assert_eq!(made.stopped(2)?, Some(Step::File));
        let mut watch = |_| {};
        let landing = open(&made.main, BRANCH, &made.task, &mut watch)?;
        let tip = landing.commit("refs/eawf/land/abc-0001")?;
        let changes = landing.changes("HEAD", &tip)?;
        let of = |name: &str| {
            let found = changes.iter().find(|change| change.shown() == name);
            found.ok_or("no such change")
        };
        write(&made.main, "one", "an edit\n")?;
        write(&made.main, "new/file", "an edit\n")?;

        let one = landing.take(of("one")?);
        let new = landing.place(of("new/file")?, NEW);

        assert!(matches!(one, Err(LandError::Dirty { .. })), "{one:?}");
        assert!(
            matches!(new, Err(LandError::UntrackedInWay { .. })),
            "{new:?}"
        );
        assert_eq!(read(&made.main, "one")?, "an edit\n");
        assert_eq!(read(&made.main, "new/file")?, "an edit\n");
        Ok(())
    }

    /// A folder that becomes a link between the look at a file and its move.
    #[cfg(unix)]
    #[test]
    fn land_repeat_moves_nothing_through_a_link() -> TestResult {
        let made = Fixture::new()?;
        write(&made.tree, "folder/deep", "deeper\n")?;
        made.task_commit("feat: deeper")?;
        assert_eq!(made.stopped(2)?, Some(Step::File));
        write(&made.outside(), "deep", "deeper\n")?;
        fs::remove_dir_all(made.main.join("folder"))?;
        std::os::unix::fs::symlink(made.outside(), made.main.join("folder"))?;
        let mut watch = |_| {};
        let landing = open(&made.main, BRANCH, &made.task, &mut watch)?;
        let tip = landing.commit("refs/eawf/land/abc-0001")?;
        let changes = landing.changes("HEAD", &tip)?;

        assert!(!landing.move_out(&changes[0], super::KEPT, NEW)?);
        fs::remove_file(made.outside().join("deep"))?;
        let placed = landing.place(&changes[0], super::OLD);

        assert_eq!(
            placed,
            Err(LandError::UntrackedInWay {
                paths: vec!["folder".to_owned()]
            })
        );
        assert!(files(&made.outside())?.is_empty());
        Ok(())
    }

    /// git takes a file for unchanged by its size and time, unless it is as
    /// new as the index.
    #[test]
    fn land_refusals_see_an_edit_as_old_as_the_index() -> TestResult {
        let made = Fixture::moved()?;
        for (key, value) in [("core.trustctime", "false"), ("core.checkStat", "minimal")] {
            git(&made.main, &["config", key, value])?;
        }
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        let touch = |name: &str| -> TestResult {
            let file = fs::File::options().write(true).open(made.main.join(name))?;
            Ok(file.set_modified(time)?)
        };
        touch("own")?;
        git(&made.main, &["update-index", "--refresh"])?;
        let edit = lines("own", &[1]).replace("own 5", "OWN 5");
        write(&made.main, "own", &edit)?;
        touch("own")?;
        touch(".git/index")?;

        let refused = refusal(made.land());

        assert_eq!(refused, ("land_checkout_dirty", vec!["own".to_owned()]));
        assert_eq!(read(&made.main, "own")?, edit);
        Ok(())
    }

    /// The process ended between the move of a file and the look at it.
    #[test]
    fn land_repeat_puts_back_an_edit_that_was_moved_when_the_landing_stopped() -> TestResult {
        for (stop, folder) in [(2, "kept"), (3, "undone")] {
            let made = Fixture::moved()?;
            let mut before = files(&made.main)?;
            made.stopped(stop)?;
            let moved = made.main.join(".git").join(WORK).join(folder);
            fs::create_dir_all(&moved)?;
            write(&made.main, "one", "an edit\n")?;
            fs::rename(made.main.join("one"), moved.join("one"))?;

            let refused = refusal(made.land());

            assert_eq!(refused, ("land_checkout_dirty", vec!["one".to_owned()]));
            before.insert(made.main.join("one"), b"an edit\n".to_vec());
            assert_eq!(files(&made.main)?, before, "{folder}");
            made.assert_nothing_left()?;
        }
        Ok(())
    }

    #[test]
    fn land_repeat_deletes_no_moved_edit_whose_place_is_taken() -> TestResult {
        for (stop, folder) in [(2, "kept"), (3, "undone")] {
            let made = Fixture::moved()?;
            made.stopped(stop)?;
            let work = made.main.join(".git").join(WORK);
            let moved = work.join(folder).join("one");
            fs::create_dir_all(work.join(folder))?;
            fs::write(&moved, "an edit\n")?;
            write(&made.main, "one", "a newer edit\n")?;
            // Each repeat makes the index it works on anew.
            let state = || -> Result<_, Box<dyn Error>> {
                let mut left = files(&work)?;
                left.remove(&work.join("index"));
                Ok((files(&made.main)?, left))
            };
            let before = state()?;

            for _ in 0..2 {
                let refused = refusal(made.land());

                assert_eq!(refused.0, "land_unfinished", "{folder}");
                assert!(refused.1[0].contains(&work.display().to_string()));
                assert_eq!(state()?, before);
            }
            fs::remove_file(moved)?;

            assert_eq!(
                refusal(made.land()),
                ("land_checkout_dirty", vec!["one".to_owned()])
            );
            assert_eq!(read(&made.main, "one")?, "a newer edit\n");
            made.assert_nothing_left()?;
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn land_repeat_puts_no_moved_edit_behind_a_link() -> TestResult {
        let made = Fixture::new()?;
        write(&made.tree, "folder/deep", "deeper\n")?;
        made.task_commit("feat: deeper")?;
        assert_eq!(made.stopped(2)?, Some(Step::File));
        let work = made.main.join(".git").join(WORK);
        fs::write(work.join("kept/folder/deep"), "an edit\n")?;
        fs::remove_dir_all(made.main.join("folder"))?;
        fs::create_dir(made.outside())?;
        std::os::unix::fs::symlink(made.outside(), made.main.join("folder"))?;

        assert_eq!(refusal(made.land()).0, "land_unfinished");

        assert!(files(&made.outside())?.is_empty());
        assert_eq!(read(&work, "kept/folder/deep")?, "an edit\n");
        Ok(())
    }

    /// An editor can hold a file open and write to it after it was moved.
    #[test]
    fn land_repeat_deletes_no_edit_of_a_file_that_was_moved() -> TestResult {
        for name in ["one", "gone"] {
            let made = Fixture::moved()?;
            let kept = made.main.join(".git").join(WORK).join("kept");
            let mut steps = 0;
            let landed = made.watched(&mut |step| {
                steps += usize::from(step == Step::File);
                if steps == 4 {
                    let _ = write(&kept, name, "an edit\n");
                }
            });

            if name == "one" {
                assert_eq!(refusal(landed).0, "land_unfinished");
                assert_eq!(read(&kept, name)?, "an edit\n");
            } else {
                // Its place is free.
                landed?;
                assert_eq!(read(&made.main, name)?, "an edit\n");
                made.assert_nothing_left()?;
            }
        }
        Ok(())
    }

    /// Lands on a checkout the arguments `set` of `git sparse-checkout` made
    /// sparse, again after each of `stops`, and whole for the first number that
    /// is past the last stop.
    fn land_on_sparse(set: &[&str], stops: impl Iterator<Item = usize>) -> TestResult {
        for stop in stops {
            let mut made = Fixture::new()?;
            for name in ["kept/file", "left/file", "left/old"] {
                write(&made.main, name, "text\n")?;
            }
            commit(&made.main, "folders")?;
            made.restart()?;
            for name in ["kept/file", "kept/new", "left/file", "left/new", "more/new"] {
                write(&made.tree, name, "landed\n")?;
            }
            fs::remove_file(made.tree.join("left/old"))?;
            made.task_commit("feat: in and out of the patterns")?;
            git(&made.main, &[&["sparse-checkout", "set"], set].concat())?;
            assert!(!made.main.join("left").exists(), "the checkout is sparse");
            let onto = head(&made.main)?;

            let stopped = made.stopped(stop)?;
            if stopped.is_some() {
                made.land()?;
            }

            let changed = git(&made.main, &["diff", "--name-status", &onto, "HEAD"])?;
            assert_eq!(
                changed,
                "M\tkept/file\nA\tkept/new\nM\tleft/file\nA\tleft/new\nD\tleft/old\nA\tmore/new\n"
            );
            for name in ["kept/file", "kept/new"] {
                assert_eq!(read(&made.main, name)?, "landed\n");
            }
            for folder in ["left", "more"] {
                assert!(!made.main.join(folder).exists(), "{folder}, {stopped:?}");
            }
            made.assert_landed()?;
            let marks = git(&made.main, &["ls-files", "-t", "left", "more", "kept"])?;
            assert_eq!(
                marks,
                "H kept/file\nH kept/new\nS left/file\nS left/new\nS more/new\n"
            );
            git(&made.main, &["sparse-checkout", "disable"])?;
            for name in ["left/file", "left/new", "more/new"] {
                assert_eq!(read(&made.main, name)?, "landed\n");
            }
            made.assert_landed()?;
            if stopped.is_none() {
                break;
            }
        }
        Ok(())
    }

    #[test]
    fn land_pick_keeps_a_checkout_sparse_by_folders_after_an_early_stop() -> TestResult {
        land_on_sparse(&["--cone", "--no-sparse-index", "kept"], 0..3)
    }

    #[test]
    fn land_pick_keeps_a_checkout_sparse_by_folders_after_a_late_stop() -> TestResult {
        land_on_sparse(&["--cone", "--no-sparse-index", "kept"], 3..)
    }

    #[test]
    fn land_pick_keeps_a_checkout_sparse_by_patterns_after_an_early_stop() -> TestResult {
        land_on_sparse(&["--no-cone", "/*", "!/left/", "!/more/"], 0..3)
    }

    #[test]
    fn land_pick_keeps_a_checkout_sparse_by_patterns_after_a_late_stop() -> TestResult {
        land_on_sparse(&["--no-cone", "/*", "!/left/", "!/more/"], 3..)
    }

    #[test]
    fn land_pick_keeps_a_checkout_with_a_sparse_index_after_an_early_stop() -> TestResult {
        land_on_sparse(&["--cone", "--sparse-index", "kept"], 0..3)
    }

    #[test]
    fn land_pick_keeps_a_checkout_with_a_sparse_index_after_a_late_stop() -> TestResult {
        land_on_sparse(&["--cone", "--sparse-index", "kept"], 3..)
    }

    /// An untracked file at a path the patterns leave out is the operator's.
    #[test]
    fn land_refusals_of_an_untracked_file_a_sparse_checkout_leaves_out() -> TestResult {
        let made = Fixture::new()?;
        write(&made.tree, "left/new", "landed\n")?;
        made.task_commit("feat: new")?;
        git(&made.main, &["sparse-checkout", "set", "--cone", "folder"])?;
        write(&made.main, "left/new", "the operator's\n")?;
        let before = made.state()?;

        let refused = refusal(made.land());

        assert_eq!(
            refused,
            ("land_untracked_in_way", vec!["left/new".to_owned()])
        );
        assert_eq!(made.state()?, before);
        Ok(())
    }

    /// The checkout of a repository whose git directory lies elsewhere has a
    /// `.git` file, as a Task's worktree does.
    #[test]
    fn land_pick_keeps_a_sparse_checkout_whose_git_directory_is_elsewhere() -> TestResult {
        let made = Fixture::moved()?;
        write(&made.tree, "folder/deep", "deeper\n")?;
        made.task_commit("feat: deeper")?;
        git(
            &made.main,
            &["sparse-checkout", "set", "--no-cone", "/*", "!/folder/"],
        )?;
        let moved = made.main.with_file_name("git");
        fs::rename(made.main.join(".git"), &moved)?;
        let moved = moved.to_string_lossy().into_owned();
        fs::write(made.main.join(".git"), format!("gitdir: {moved}\n"))?;
        git(&made.main, &["worktree", "repair"])?;

        made.land()?;

        assert!(!made.main.join("folder").exists());
        assert_eq!(git(&made.main, &["status", "--porcelain=v1"])?, "");
        assert_eq!(made.landings()?, 2);
        Ok(())
    }

    /// A file the operator makes after a stop, at a path the patterns leave
    /// out, stays as it is, and the index does not call it left out. git
    /// takes that mark off itself unless it is set to expect such files.
    fn make_a_file_outside_the_patterns(expected: &str) -> TestResult {
        let mut finished = 0;
        for stop in 0.. {
            let made = Fixture::new()?;
            write(&made.tree, "left/new", "landed\n")?;
            write(&made.tree, "one", "landed\n")?;
            made.task_commit("feat: new")?;
            git(&made.main, &["sparse-checkout", "set", "--cone", "folder"])?;
            let setting = "sparse.expectFilesOutsideOfPatterns";
            git(&made.main, &["config", setting, expected])?;
            let stopped = made.stopped(stop)?;
            let before = git(&made.main, &["ls-files", "left/new"])?;
            write(&made.main, "left/new", "the operator's\n")?;

            let landed = made.land();

            let case = format!("{expected}, {stopped:?}, {landed:?}");
            assert_eq!(read(&made.main, "left/new")?, "the operator's\n", "{case}");
            if landed.is_ok() && before.is_empty() {
                let mark = git(&made.main, &["ls-files", "-t", "left/new"])?;
                assert_eq!(mark, "H left/new\n", "{case}");
                finished += 1;
            }
            if stopped.is_none() {
                break;
            }
        }
        assert!(finished > 0, "no repeat put the index in place");
        Ok(())
    }

    #[test]
    fn land_repeat_keeps_a_file_made_where_a_sparse_checkout_has_none() -> TestResult {
        make_a_file_outside_the_patterns("false")
    }

    #[test]
    fn land_repeat_keeps_a_file_made_where_a_sparse_checkout_has_none_and_git_expects_one()
    -> TestResult {
        make_a_file_outside_the_patterns("true")
    }
}
