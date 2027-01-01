//! git calls that start no program but git.
//!
//! A worker writes the files of its worktree, and a repository can name a
//! script there as a filter, a hook, a diff driver or a file system
//! monitor. git would start it as the caller, outside the Run's jail. A
//! repository inside the worktree is worse: the worker writes its
//! configuration too, and git starts a second git in it. The options of the
//! first reach the second, but they turn off only the names the first one's
//! configuration has, not a filter the worker named there. Every call the hub makes on a Run's worktree
//! goes through [`closed`] or [`add`].

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::Duration;

use crate::hold;
use crate::run::{self, GitError};

/// The subcommands that are asked what the configuration or a name says and
/// start no program. They run with no option of this module, which would
/// change the answer, but for [`AS_COMMITTED`] where objects are read.
const READS: [&str; 2] = ["config", "rev-parse"];

/// The option under which git reads each object as it was committed, and not
/// the one a ref of `git replace` puts in its place.
const AS_COMMITTED: &str = "--no-replace-objects";

/// The subcommands that start no program once [`Drivers::off`] is applied.
/// `add` is not among them, as it starts git in a repository inside the
/// worktree: see [`add`].
const CLOSABLE: [&str; 17] = [
    "cat-file",
    "check-attr",
    "checkout-index",
    "commit-tree",
    "diff",
    "hash-object",
    "ls-files",
    "ls-tree",
    "merge-base",
    "merge-tree",
    "read-tree",
    "reset",
    "rev-list",
    "update-index",
    "update-ref",
    "worktree",
    "write-tree",
];

/// The settings every closed call starts with: no file system monitor, no
/// hook folder, no git started in a submodule, and [`ON_DISK`].
const OFF: [&str; 5] = [
    "core.fsmonitor=false",
    HOOKS_OFF,
    "submodule.recurse=false",
    ON_DISK[0],
    ON_DISK[1],
];

/// The settings under which git has the system write objects and references to
/// its disk, which it leaves to the system by default. The hub's records name
/// commits and branches, and must not outlive them in a loss of power. Objects
/// one call adds are flushed together, as a flush for each makes a commit of
/// many files slow; git promises that to be as safe on macOS and Windows only,
/// so a landing syncs its objects itself. git knows the settings since 2.36,
/// and an earlier one passes over them. `git merge-tree` does not read them.
const ON_DISK: [&str; 2] = [
    "core.fsync=loose-object,reference",
    "core.fsyncMethod=batch",
];

/// The setting that makes a Task's worktree a full one. Its worker can write
/// the patterns that leave files out, and git passes over a file that is left
/// out. In the main checkout they are the operator's choice.
const SPARSE_OFF: [&str; 2] = ["-c", "core.sparseCheckout=false"];

/// The setting that takes away the operator's own ignore file, also the one
/// git looks for in the home folder when none is configured.
const IGNORE_FILE_OFF: &str = "core.excludesFile=";

/// A hook folder that holds no hook: the null device.
#[cfg(not(windows))]
const HOOKS_OFF: &str = "core.hooksPath=/dev/null";
#[cfg(windows)]
const HOOKS_OFF: &str = "core.hooksPath=NUL";

/// The options of `git diff` that keep it from starting a diff or text
/// conversion driver, or a git in a submodule: `git status` for whether it
/// changed, `git diff` when `diff.submodule` asks for its changes.
const DIFF_OFF: [&str; 4] = [
    "--no-ext-diff",
    "--no-textconv",
    "--ignore-submodules=dirty",
    "--submodule=short",
];

/// The settings of `git diff` that have no option, at git's own defaults: it
/// writes what it learnt of the files into the index, and prints an empty
/// line of context with its space.
const DIFF_PINNED: [&str; 4] = [
    "-c",
    "diff.autoRefreshIndex=true",
    "-c",
    "diff.suppressBlankEmpty=false",
];

/// The option that names the git directory of a call.
const GIT_DIR: &str = "--git-dir=";

/// The setting of a call with [`GIT_DIR`], whose index is a copy: it is
/// written as one file, which can take the place of the first.
const WHOLE_INDEX: [&str; 2] = ["-c", "core.splitIndex=false"];

/// What takes the place of a configured merge driver: git's own merge of
/// text. An empty driver would keep one side without a word. A file git does
/// not merge, as a binary one, is a conflict.
const OWN_MERGE: &str = "git merge-file --quiet --marker-size=%L %A %O %B || exit 1";

/// How many paths one call is given, well below every system's limit on the
/// length of a command line.
const PATHS_PER_CALL: usize = 200;

/// What `git ls-files --stage` prints before an entry that is a repository
/// of its own.
const GITLINK: &[u8] = b"160000 ";

/// The filters and hooks the configuration of a repository names, from
/// every configuration file, and whose ignore file it names.
struct Drivers {
    /// The filters, each with whether it runs a program on the way into the
    /// store.
    filters: BTreeMap<String, bool>,
    /// The hooks the configuration defines, which git runs since 2.54 and
    /// `core.hooksPath` does not turn off.
    hooks: BTreeSet<String>,
    /// Whether the ignore file is one a worker's git reads too, named by the
    /// repository or the system. The one of the operator is not: it would
    /// hide files from the hub that the worker sees and reports.
    shared_ignore_file: bool,
    /// The merge drivers.
    merges: BTreeSet<String>,
}

impl Drivers {
    /// Reads what the git of `dir` finds configured, for at most `limit`.
    ///
    /// # Errors
    ///
    /// Returns [`GitError::Program`] for a name `git -c` would read as
    /// another one, [`GitError::Failed`] when git cannot read the
    /// configuration, and as [`run::within`].
    fn read(dir: &Path, limit: Duration) -> Result<Self, GitError> {
        let args = [
            "config",
            "--null",
            "--show-scope",
            "--get-regexp",
            r"^((filter|hook|merge)\.|core\.excludesfile$)",
        ];
        let found = run::decoded(&run::within(dir, &args, limit, None)?);
        // git exits 1 when no setting matches.
        if !matches!(found.status, Some(0 | 1)) {
            return Err(run::failed(&args, &found));
        }
        // Whether each filter's `clean` and `process` is set; the last value
        // of a setting counts.
        let mut programs: BTreeMap<String, [bool; 2]> = BTreeMap::new();
        let mut hooks = BTreeSet::new();
        let mut merges = BTreeSet::new();
        let mut shared_ignore_file = false;
        let fields: Vec<&str> = found.stdout.split_terminator('\0').collect();
        for &[scope, entry] in fields.as_chunks::<2>().0 {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            if key == "core.excludesfile" {
                shared_ignore_file = matches!(scope, "system" | "local" | "worktree");
                continue;
            }
            // A key such as `hook.jobs` names no driver.
            let Some((kind, name, setting)) = key.split_once('.').and_then(|(kind, rest)| {
                let (name, setting) = rest.rsplit_once('.')?;
                Some((kind, name, setting))
            }) else {
                continue;
            };
            if kind == "merge" {
                merges.insert(name.to_owned());
                continue;
            }
            settable(kind, name)?;
            if kind == "hook" {
                hooks.insert(name.to_owned());
                continue;
            }
            let [clean, process] = programs.entry(name.to_owned()).or_default();
            match setting {
                "clean" => *clean = !value.is_empty(),
                "process" => *process = !value.is_empty(),
                _ => {}
            }
        }
        let filters = programs
            .into_iter()
            .map(|(name, [clean, process])| (name, clean || process))
            .collect();
        Ok(Self {
            filters,
            hooks,
            shared_ignore_file,
            merges,
        })
    }

    /// Returns the options that put [`OWN_MERGE`] in the place of every merge
    /// driver.
    ///
    /// # Errors
    ///
    /// As [`settable`].
    fn own_merge(&self) -> Result<Vec<OsString>, GitError> {
        let mut options = Vec::new();
        for name in &self.merges {
            settable("merge", name)?;
            options.push("-c".into());
            options.push(format!("merge.{name}.driver={OWN_MERGE}").into());
        }
        Ok(options)
    }

    /// Returns the options that turn every one of them off, [`OFF`], and
    /// [`IGNORE_FILE_OFF`] unless the ignore file is a shared one.
    fn off(&self) -> Vec<OsString> {
        let filters = self.filters.keys().flat_map(|name| {
            ["clean=", "smudge=", "process=", "required=false"]
                .map(|setting| format!("filter.{name}.{setting}"))
        });
        let hooks = self
            .hooks
            .iter()
            .map(|name| format!("hook.{name}.enabled=false"));
        let ignore_file = (!self.shared_ignore_file).then_some(IGNORE_FILE_OFF);
        OFF.into_iter()
            .chain(ignore_file)
            .map(str::to_owned)
            .chain(filters)
            .chain(hooks)
            .flat_map(|setting| ["-c".into(), setting.into()])
            .collect()
    }
}

/// Checks that `git -c` can set the driver `name` of `kind`: it ends the key
/// at the first `=`, and a name that is not UTF-8 was replaced when it was
/// read, so either would stay on.
///
/// # Errors
///
/// Returns [`GitError::Program`] for such a name.
fn settable(kind: &str, name: &str) -> Result<(), GitError> {
    if name.contains(['=', char::REPLACEMENT_CHARACTER]) {
        return Err(GitError::Program {
            what: format!("{kind}.{name}"),
        });
    }
    Ok(())
}

/// Runs `git -C <dir> <args>` for at most `limit`, with everything off that
/// makes git start another program: the file system monitor, the hooks of a
/// folder and of the configuration, filters, diff and text conversion
/// drivers, and git in a submodule. A merge driver is replaced by git's own
/// merge of text. An option of `args` before the subcommand must hold its own
/// value.
///
/// The operator's own ignore file does not count, as a worker's git does not
/// read it. The ignore files of the repository do, and one that the
/// configuration of the repository or of the system names.
///
/// A linked worktree is taken for a full one, whatever sparse checkout says.
/// What `git replace` put in the place of an object does not count.
///
/// A call that writes files writes them as the store holds them, with no
/// filter applied. One killed at `limit` leaves no lock file behind, unless
/// a program of it may still run.
///
/// Returns what git gave back, whatever its status.
///
/// # Errors
///
/// Returns [`GitError::Program`] for a subcommand not known to be closed
/// this way and for a configured name git cannot be told to turn off, and
/// as [`run::within`].
pub fn closed<S: AsRef<OsStr>>(
    dir: &Path,
    args: &[S],
    limit: Duration,
) -> Result<Output, GitError> {
    closed_on(linked(dir), dir, args, limit)
}

/// Returns `dir` when it is a linked worktree, as only those are a Task's.
fn linked(dir: &Path) -> Option<&Path> {
    dir.join(".git").is_file().then_some(dir)
}

/// Returns the standard input of a call that may write in `worktree`, or in
/// none that is a Task's.
///
/// # Errors
///
/// As [`hold::input`].
fn input(worktree: Option<&Path>) -> Result<Option<File>, GitError> {
    worktree.map_or(Ok(None), hold::input)
}

/// [`closed`], where a call that may write does so in `worktree`: it holds
/// the lock of that one while a process of it lives.
///
/// # Errors
///
/// As [`closed`], and [`GitError::Spawn`] when the lock cannot be taken.
fn closed_on<S: AsRef<OsStr>>(
    worktree: Option<&Path>,
    dir: &Path,
    args: &[S],
    limit: Duration,
) -> Result<Output, GitError> {
    closed_with(worktree.is_some(), || input(worktree), dir, args, limit)
}

/// [`closed`] on the main checkout `dir`, which no Run works in. On Unix the
/// call has the locked file `turn` as its standard input, so the lock stays
/// for as long as a process of the call lives, also one that outlives its
/// caller; on Windows the call ends with its caller. What a sparse checkout
/// leaves out stays left out, also where the `.git` of `dir` is a file.
///
/// With an option `--git-dir=<folder>` before the subcommand the index of
/// that folder is written, as one file, and no lock file is removed when the
/// call is killed.
///
/// # Errors
///
/// As [`closed`], and [`GitError::Spawn`] when `turn` cannot be shared.
pub(crate) fn in_turn<S: AsRef<OsStr>>(
    turn: &File,
    dir: &Path,
    args: &[S],
    limit: Duration,
) -> Result<Output, GitError> {
    let input = || {
        if cfg!(windows) {
            return Ok(None);
        }
        turn.try_clone().map(Some).map_err(|error| GitError::Spawn {
            detail: error.to_string(),
        })
    };
    closed_with(false, input, dir, args, limit)
}

/// [`closed`] with the standard input `input` returns, which is not asked for
/// one of [`READS`]. `full` says that `dir` is a Task's worktree, which is
/// taken for a full one.
///
/// # Errors
///
/// As [`closed`] and `input`.
fn closed_with<S: AsRef<OsStr>>(
    full: bool,
    input: impl FnOnce() -> Result<Option<File>, GitError>,
    dir: &Path,
    args: &[S],
    limit: Duration,
) -> Result<Output, GitError> {
    let named = args
        .iter()
        .position(|arg| !arg.as_ref().as_encoded_bytes().starts_with(b"-"));
    let (before, after) = args.split_at(named.map_or(args.len(), |at| at + 1));
    let subcommand = before
        .last()
        .map(|arg| arg.as_ref().to_string_lossy().into_owned())
        .unwrap_or_default();
    if READS.contains(&subcommand.as_str()) {
        if subcommand == "config" {
            return run::within(dir, args, limit, None);
        }
        let mut all = vec![OsString::from(AS_COMMITTED)];
        all.extend(args.iter().map(|arg| arg.as_ref().to_owned()));
        return run::within(dir, &all, limit, None);
    }
    if !CLOSABLE.contains(&subcommand.as_str()) {
        return Err(GitError::Program {
            what: format!("git {subcommand}"),
        });
    }
    // `git worktree` runs in the main checkout and makes one of a Task.
    let full = full || subcommand == "worktree";
    closed_call(dir, full, &subcommand, (before, after), limit, input()?)
}

/// Runs the call of [`closed`] whose arguments up to the subcommand are
/// `before` and whose others are `after`, with the standard input `input`,
/// passing over every sparse setting when `full`.
///
/// # Errors
///
/// As [`Drivers::read`].
fn closed_call<S: AsRef<OsStr>>(
    dir: &Path,
    full: bool,
    subcommand: &str,
    (before, after): (&[S], &[S]),
    limit: Duration,
    input: Option<File>,
) -> Result<Output, GitError> {
    let drivers = Drivers::read(dir, limit)?;
    let mut all = vec![OsString::from(AS_COMMITTED)];
    all.extend(drivers.off());
    if full {
        all.extend(SPARSE_OFF.map(OsString::from));
    }
    if subcommand == "merge-tree" {
        all.extend(drivers.own_merge()?);
    }
    let elsewhere = before.iter().any(|arg| {
        let arg = arg.as_ref().as_encoded_bytes();
        arg.starts_with(GIT_DIR.as_bytes())
    });
    if elsewhere {
        all.extend(WHOLE_INDEX.map(OsString::from));
    }
    if subcommand == "diff" {
        all.extend(DIFF_PINNED.map(OsString::from));
    }
    all.extend(before.iter().map(|arg| arg.as_ref().to_owned()));
    if subcommand == "diff" {
        all.extend(DIFF_OFF.map(OsString::from));
    }
    all.extend(after.iter().map(|arg| arg.as_ref().to_owned()));
    // A lock file that is there already belongs to another git, as does
    // every one of `dir` when the call has another git directory.
    let free: Vec<PathBuf> = lock_files(dir, subcommand, after)
        .into_iter()
        .filter(|lock| !elsewhere && fs::symlink_metadata(lock).is_err())
        .collect();
    run::within(dir, &all, limit, input.as_ref()).map_err(|error| {
        unlock(&error, &free);
        match error {
            // The caller knows the call without the options added here.
            GitError::TimedOut { seconds, gone, .. } => GitError::TimedOut {
                command: run::joined(&before.iter().chain(after).collect::<Vec<_>>()),
                seconds,
                gone,
            },
            GitError::Spawn { .. }
            | GitError::Failed { .. }
            | GitError::Program { .. }
            | GitError::Nested { .. } => error,
        }
    })
}

/// Removes the lock files `free`, which were not there before the call that
/// failed with `error`, when it was killed and none of its programs is left
/// to hold them. Each later git would refuse to run beside them; one that
/// stays makes the next call say so.
fn unlock(error: &GitError, free: &[PathBuf]) {
    if let GitError::TimedOut { gone: true, .. } = error {
        for lock in free {
            let _ = fs::remove_file(lock);
        }
    }
}

/// The lock files `git -C <dir> <subcommand> <args>` may hold; none for a
/// subcommand that takes none, and for a `dir` whose git directory is not
/// found.
fn lock_files<S: AsRef<OsStr>>(dir: &Path, subcommand: &str, args: &[S]) -> Vec<PathBuf> {
    let read = |file: PathBuf| {
        let text = fs::read_to_string(file).ok()?;
        Some(text.trim_end_matches(['\r', '\n']).to_owned())
    };
    let dot_git = dir.join(".git");
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else if let Some(named) = read(dot_git)
        && let Some(named) = named.strip_prefix("gitdir: ")
    {
        dir.join(named)
    } else {
        return Vec::new();
    };
    // The branches are in the repository's own git directory, which the one
    // of a linked worktree names.
    let branch = |name: &str| {
        let common = read(git_dir.join("commondir"))
            .map_or_else(|| git_dir.clone(), |common| git_dir.join(common));
        common.join(format!("{name}.lock"))
    };
    let index = git_dir.join("index.lock");
    let head = git_dir.join("HEAD.lock");
    match subcommand {
        "add" | "diff" | "read-tree" | "update-index" => vec![index],
        // It writes where HEAD was to `ORIG_HEAD`, and HEAD once more.
        "reset" => {
            let mut locks = vec![index, head, git_dir.join("ORIG_HEAD.lock")];
            if let Some(text) = read(git_dir.join("HEAD"))
                && let Some(name) = text.strip_prefix("ref: ")
            {
                locks.push(branch(name));
            }
            locks
        }
        "update-ref" => {
            let name = args
                .iter()
                .map(|arg| arg.as_ref().to_string_lossy())
                .find(|arg| !arg.starts_with('-'));
            let mut locks = vec![head];
            locks.extend(name.map(|name| branch(&name)));
            locks
        }
        _ => Vec::new(),
    }
}

/// [`closed`], returning git's standard output, decoded lossily.
///
/// # Errors
///
/// As [`closed`], and [`GitError::Failed`] when git exits other than 0.
pub(crate) fn checked<S: AsRef<OsStr>>(
    dir: &Path,
    args: &[S],
    limit: Duration,
) -> Result<String, GitError> {
    run::success(args, run::decoded(&closed(dir, args, limit)?))
}

/// [`checked`] with the call `args` in the main checkout `main` that makes
/// the worktree `path`, whose missing parent folders are made.
///
/// # Errors
///
/// As [`checked`], and [`GitError::Spawn`] when the worktree's lock cannot
/// be taken.
pub(crate) fn making<S: AsRef<OsStr>>(
    path: &Path,
    main: &Path,
    args: &[S],
    limit: Duration,
) -> Result<String, GitError> {
    run::success(
        args,
        run::decoded(&closed_on(Some(path), main, args, limit)?),
    )
}

/// Runs `git add <options> -- <paths>` in the worktree `dir`, closed as
/// [`closed`] says and each path taken literally, in as many calls as the
/// number of paths needs, each for at most `limit`. No path does nothing.
///
/// # Errors
///
/// Returns [`GitError::Nested`] when a path is, holds or lies in a
/// repository of its own, in which `git add` would start git under the configuration of that
/// repository; nothing of its call is added then. Otherwise as [`checked`].
pub fn add<S: AsRef<OsStr>>(
    dir: &Path,
    options: &[&str],
    paths: &[S],
    limit: Duration,
) -> Result<(), GitError> {
    for some in paths.chunks(PATHS_PER_CALL) {
        refuse_nested(dir, some, limit)?;
        let before = ["--literal-pathspecs", "add"].map(OsStr::new);
        let after: Vec<&OsStr> = options
            .iter()
            .map(OsStr::new)
            .chain([OsStr::new("--")])
            .chain(some.iter().map(AsRef::as_ref))
            .collect();
        let worktree = linked(dir);
        let output = closed_call(
            dir,
            worktree.is_some(),
            "add",
            (&before, &after),
            limit,
            input(worktree)?,
        )?;
        run::success(&[&before[..], &after].concat(), run::decoded(&output))?;
    }
    Ok(())
}

/// Takes the files `paths` out of the index of the worktree `dir`, whatever
/// is at their place in the working tree, in as many calls as the number of
/// paths needs, each for at most `limit`. No path does nothing.
///
/// # Errors
///
/// As [`checked`].
pub(crate) fn remove<S: AsRef<OsStr>>(
    dir: &Path,
    paths: &[S],
    limit: Duration,
) -> Result<(), GitError> {
    for some in paths.chunks(PATHS_PER_CALL) {
        let args: Vec<&OsStr> = ["update-index", "--force-remove", "--"]
            .iter()
            .map(OsStr::new)
            .chain(some.iter().map(AsRef::as_ref))
            .collect();
        checked(dir, &args, limit)?;
    }
    Ok(())
}

/// Lists the entries of `paths` in the worktree `dir` with `git ls-files`
/// and `options`, each path taken literally, as the bytes git prints.
///
/// # Errors
///
/// As [`printed`].
fn listed<S: AsRef<OsStr>>(
    dir: &Path,
    options: &[&str],
    paths: &[S],
    limit: Duration,
) -> Result<Vec<Vec<u8>>, GitError> {
    let args: Vec<&OsStr> = ["--literal-pathspecs", "ls-files", "-z"]
        .iter()
        .chain(options)
        .map(OsStr::new)
        .chain([OsStr::new("--")])
        .chain(paths.iter().map(AsRef::as_ref))
        .collect();
    let printed = printed(dir, &args, limit)?;
    Ok(printed
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(<[u8]>::to_vec)
        .collect())
}

/// [`closed`], returning git's standard output as it is.
///
/// # Errors
///
/// As [`checked`].
fn printed<S: AsRef<OsStr>>(dir: &Path, args: &[S], limit: Duration) -> Result<Vec<u8>, GitError> {
    let output = closed(dir, args, limit)?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    Err(run::failed(args, &run::decoded(&output)))
}

/// The file name git printed as `name`.
#[cfg(unix)]
#[must_use]
pub fn os_name(name: &[u8]) -> OsString {
    <OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name).to_owned()
}

/// The file name git printed as `name`, which is UTF-8 on Windows.
#[cfg(not(unix))]
#[must_use]
pub fn os_name(name: &[u8]) -> OsString {
    String::from_utf8_lossy(name).into_owned().into()
}

/// Whether the folder `folder` holds a `.git`.
fn is_repository(folder: &Path) -> bool {
    fs::symlink_metadata(folder.join(".git")).is_ok()
}

/// Checks that none of `paths` in the worktree `dir` is, holds or lies in a
/// repository of its own: a tracked one with a `.git` in it, or an
/// untracked one.
///
/// # Errors
///
/// Returns [`GitError::Nested`] naming the first and as [`checked`].
fn refuse_nested<S: AsRef<OsStr>>(
    dir: &Path,
    paths: &[S],
    limit: Duration,
) -> Result<(), GitError> {
    let nested = |path: &[u8]| GitError::Nested {
        path: String::from_utf8_lossy(path).into_owned(),
    };
    let mut known: Vec<Vec<u8>> = Vec::new();
    for entry in listed(dir, &["--stage"], paths, limit)? {
        let Some(tab) = entry.iter().position(|byte| *byte == b'\t') else {
            continue;
        };
        let path = &entry[tab + 1..];
        if entry.starts_with(GITLINK) && is_repository(&dir.join(os_name(path))) {
            return Err(nested(path));
        }
        known.push(path.to_vec());
    }
    for path in listed(dir, &["--others", "--exclude-standard"], paths, limit)? {
        // git names an untracked repository as a folder and lists none of
        // its files.
        if let Some(path) = path.strip_suffix(b"/") {
            return Err(nested(path));
        }
        known.push(path);
    }
    // `git add` leaves a file of a nested repository out without a word. A
    // folder with a `.git` that is none is listed like any other.
    for path in paths.iter().map(AsRef::as_ref) {
        let bytes = path.as_encoded_bytes();
        let listed = || {
            known.iter().any(|known| {
                known
                    .strip_prefix(bytes)
                    .is_some_and(|rest| matches!(rest.first(), None | Some(b'/')))
            })
        };
        let inside = Path::new(path)
            .ancestors()
            .skip(1)
            .filter(|folder| !folder.as_os_str().is_empty())
            .any(|folder| is_repository(&dir.join(folder)));
        if inside && !listed() {
            return Err(nested(bytes));
        }
    }
    Ok(())
}

/// Returns the first file `paths` name in the worktree `dir`, or hold as
/// folders, that goes through a filter with a program on the way into the
/// store, and that filter's name; `None` when no file does.
///
/// Both the attributes of the worktree and those of the index count. The
/// worker writes the first, and could take away the filter that encrypts a
/// file; the index must hold what HEAD does.
///
/// # Errors
///
/// As [`checked`].
pub(crate) fn filtered<S: AsRef<OsStr>>(
    dir: &Path,
    paths: &[S],
    limit: Duration,
) -> Result<Option<(String, String)>, GitError> {
    let filters = Drivers::read(dir, limit)?.filters;
    if !filters.values().any(|runs| *runs) {
        return Ok(None);
    }
    let options = [
        "--cached",
        "--others",
        "--exclude-standard",
        "--deduplicate",
    ];
    for some in paths.chunks(PATHS_PER_CALL) {
        // Only a regular file has content to filter: a deleted path or a
        // link has none.
        let files: Vec<OsString> = listed(dir, &options, some, limit)?
            .iter()
            .map(|path| os_name(path))
            .filter(|path| fs::symlink_metadata(dir.join(path)).is_ok_and(|found| found.is_file()))
            .collect();
        for files in files.chunks(PATHS_PER_CALL) {
            for from in [&["check-attr"][..], &["check-attr", "--cached"]] {
                let args: Vec<&OsStr> = from
                    .iter()
                    .chain(&["-z", "filter", "--"])
                    .map(OsStr::new)
                    .chain(files.iter().map(OsString::as_os_str))
                    .collect();
                let printed = checked(dir, &args, limit)?;
                let fields: Vec<&str> = printed.split_terminator('\0').collect();
                for &[path, _, filter] in fields.as_chunks::<3>().0 {
                    if filters.get(filter).is_some_and(|runs| *runs) {
                        return Ok(Some((path.to_owned(), filter.to_owned())));
                    }
                }
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use eawf_layout::Repo;

    use super::{Drivers, add, closed, filtered, lock_files};
    use crate::{CALL_LIMIT, GitError};

    type TestResult = Result<(), Box<dyn Error>>;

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
            return Err(format!("git {} failed", args.join(" ")).into());
        }
        Ok(String::from_utf8(output.stdout)?)
    }

    /// Makes a repository at `dir` with the tracked file `file`.
    fn repository(dir: &Path) -> TestResult {
        fs::create_dir_all(dir)?;
        git(dir, &["init", "--quiet", "--initial-branch=main"])?;
        git(dir, &["config", "user.name", "eawf fixture"])?;
        git(dir, &["config", "user.email", ""])?;
        // Git for Windows turns it on for the whole system, and a checkout
        // then writes other bytes than were committed.
        git(dir, &["config", "core.autocrlf", "false"])?;
        fs::write(dir.join("file"), "one\n")?;
        git(dir, &["add", "file"])?;
        git(dir, &["commit", "--quiet", "-m", "one"])?;
        Ok(())
    }

    /// A repository in a temporary folder, and a marker file outside it that
    /// [`marking`] names.
    fn fixture() -> Result<(tempfile::TempDir, PathBuf, PathBuf), Box<dyn Error>> {
        let root = tempfile::tempdir()?;
        // git cannot add a linked worktree under a Windows `\\?\` path.
        let base = Repo::without_verbatim_prefix(fs::canonicalize(root.path())?);
        let dir = base.join("main");
        repository(&dir)?;
        Ok((root, dir, base.join("ran")))
    }

    /// A shell command that leaves `marker` behind.
    fn marking(marker: &Path) -> String {
        format!(
            "echo ran >> '{}'; cat",
            marker.display().to_string().replace('\\', "/")
        )
    }

    /// Makes the repository `sub` in `dir`, whose own configuration names a
    /// filter that leaves `marker` behind, with a file git must read again.
    fn nested(dir: &Path, marker: &Path) -> TestResult {
        let sub = dir.join("sub");
        repository(&sub)?;
        git(&sub, &["config", "filter.inner.clean", &marking(marker)])?;
        fs::write(sub.join(".gitattributes"), "* filter=inner\n")?;
        fs::write(sub.join("file"), "two\n")?;
        Ok(())
    }

    /// Gives the repository `dir` a hook `name` that leaves `marker` behind.
    fn hook(dir: &Path, name: &str, marker: &Path) -> TestResult {
        let hook = dir.join(".git").join("hooks").join(name);
        fs::create_dir_all(hook.parent().ok_or("no parent")?)?;
        fs::write(&hook, format!("#!/bin/sh\n{}\n", marking(marker)))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755))?;
        }
        Ok(())
    }

    #[test]
    fn closed_calls_have_git_write_objects_and_references_to_the_disk() -> TestResult {
        let (_root, dir, _) = fixture()?;
        git(&dir, &["config", "core.fsync", "none"])?;
        git(&dir, &["config", "core.fsyncMethod", "writeout-only"])?;
        let options = Drivers::read(&dir, CALL_LIMIT)?.off();

        let args: Vec<&str> = options
            .iter()
            .filter_map(|option| option.to_str())
            .collect();
        let set = |name: &str| git(&dir, &[&args[..], &["config", "--get", name]].concat());

        assert_eq!(set("core.fsync")?, "loose-object,reference\n");
        assert_eq!(set("core.fsyncMethod")?, "batch\n");
        Ok(())
    }

    #[test]
    fn a_lock_stays_while_the_git_that_made_it_may_still_run() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let lock = dir.path().join("index.lock");
        for gone in [false, true] {
            fs::write(&lock, "")?;
            let error = GitError::TimedOut {
                command: "add".to_owned(),
                seconds: 60,
                gone,
            };
            super::unlock(&error, std::slice::from_ref(&lock));
            assert_eq!(lock.exists(), !gone);
        }
        Ok(())
    }

    /// Whoever has the file open shares its lock.
    #[cfg(unix)]
    #[test]
    fn a_call_in_a_turn_has_the_locked_file_open() -> TestResult {
        let (_root, dir, _) = fixture()?;
        let path = dir.join(".git").join("turn");
        fs::write(&path, "the turn\n")?;
        let turn = fs::File::open(&path)?;
        let args = ["hash-object", "--no-filters", "--stdin"];

        let output = super::in_turn(&turn, &dir, &args, CALL_LIMIT)?;

        let path = path.to_string_lossy().into_owned();
        let expected = git(&dir, &["hash-object", "--no-filters", &path])?;
        assert_eq!(String::from_utf8(output.stdout)?, expected);
        Ok(())
    }

    #[test]
    fn a_closed_diff_starts_no_driver_filter_or_git_in_a_nested_repository() -> TestResult {
        let (_root, dir, marker) = fixture()?;
        nested(&dir, &marker)?;
        git(&dir, &["add", "file", "sub"])?;
        fs::write(
            dir.join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = x\n\tignore = none\n",
        )?;
        fs::write(dir.join(".gitattributes"), "* diff=mark filter=mark\n")?;
        fs::write(dir.join("file"), "two\n")?;
        let command = marking(&marker);
        for key in [
            "diff.external",
            "diff.mark.command",
            "diff.mark.textconv",
            "filter.mark.clean",
        ] {
            git(&dir, &["config", key, &command])?;
        }

        let output = closed(&dir, &["diff", "HEAD"], CALL_LIMIT)?;

        assert!(output.status.success());
        let text = String::from_utf8(output.stdout)?;
        assert!(text.contains("-one\n+two\n"), "{text}");
        assert!(!marker.exists(), "a program ran");
        // The driver's output is no diff, so git may fail here.
        let _ = git(&dir, &["diff", "HEAD"]);
        assert!(marker.exists(), "the programs are set up");
        Ok(())
    }

    #[test]
    fn a_closed_call_reads_each_object_as_it_was_committed() -> TestResult {
        let (_root, dir, _) = fixture()?;
        fs::write(dir.join("file"), "two\n")?;
        git(&dir, &["commit", "--quiet", "-a", "-m", "two"])?;
        let of = |name: &str| git(&dir, &["rev-parse", name]).map(|id| id.trim().to_owned());
        let tree = of("HEAD^{tree}")?;
        let diff = ["diff", "HEAD~1", "HEAD"];

        git(&dir, &["replace", &of("HEAD:file")?, &of("HEAD~1:file")?])?;
        assert!(!git(&dir, &diff)?.contains("+two"), "the blob is replaced");
        let shown = String::from_utf8(closed(&dir, &diff, CALL_LIMIT)?.stdout)?;
        assert!(shown.contains("-one\n+two\n"), "{shown}");

        git(&dir, &["replace", &of("HEAD")?, &of("HEAD~1")?])?;
        assert_ne!(of("HEAD^{tree}")?, tree, "the commit is replaced");
        let read = closed(&dir, &["rev-parse", "HEAD^{tree}"], CALL_LIMIT)?;
        assert_eq!(String::from_utf8(read.stdout)?.trim(), tree);
        Ok(())
    }

    #[test]
    fn add_refuses_a_nested_repository_and_starts_no_git_in_it() -> TestResult {
        let (_root, dir, marker) = fixture()?;
        nested(&dir, &marker)?;
        fs::create_dir(dir.join("folder"))?;
        fs::rename(dir.join("sub"), dir.join("folder").join("sub"))?;
        let refused = Err(GitError::Nested {
            path: "folder/sub".to_owned(),
        });

        let untracked = add(&dir, &[], &["file", "folder"], CALL_LIMIT);
        assert_eq!(untracked, refused);
        git(&dir, &["add", "folder"])?;
        // As long as the committed text, so git must read it to compare.
        fs::write(dir.join("folder/sub/file"), "six\n")?;
        let tracked = add(&dir, &[], &["folder"], CALL_LIMIT);

        assert_eq!(tracked, refused);
        assert!(!marker.exists(), "git ran in the nested repository");
        git(&dir, &["add", "folder"])?;
        assert!(marker.exists(), "git add does run it");
        Ok(())
    }

    #[test]
    fn add_refuses_a_file_that_lies_in_a_nested_repository() -> TestResult {
        let (_root, dir, marker) = fixture()?;
        nested(&dir, &marker)?;
        // A folder with a `.git` that is no repository, whose files git adds.
        fs::create_dir_all(dir.join("plain/.git"))?;
        fs::write(dir.join("plain/file"), "plain\n")?;
        fs::write(dir.join("file"), "two\n")?;

        for tracked in [false, true] {
            if tracked {
                git(&dir, &["add", "sub"])?;
            }
            let refused = add(&dir, &[], &["file", "sub/file"], CALL_LIMIT);
            assert!(
                matches!(&refused, Err(GitError::Nested { path }) if path.starts_with("sub")),
                "{refused:?}"
            );
        }
        add(&dir, &[], &["file", "plain/file"], CALL_LIMIT)?;
        let staged = git(&dir, &["diff", "--cached", "--name-only"])?;
        assert_eq!(staged, "file\nplain/file\nsub\n");
        Ok(())
    }

    /// Gives `dir` a filter with a program, committed for `*.key`, and a
    /// tracked file of that kind.
    fn encrypting(dir: &Path) -> TestResult {
        git(dir, &["config", "filter.lock.clean", "cat"])?;
        fs::write(dir.join(".gitattributes"), "*.key filter=lock\n")?;
        fs::create_dir(dir.join("folder"))?;
        fs::write(dir.join("folder/a.key"), "one\n")?;
        git(dir, &["add", ".gitattributes", "folder"])?;
        git(dir, &["commit", "--quiet", "-m", "filter"])?;
        Ok(())
    }

    #[test]
    fn a_filter_counts_when_only_the_worktree_or_only_the_index_names_it() -> TestResult {
        let (_root, dir, _marker) = fixture()?;
        encrypting(&dir)?;
        fs::write(dir.join("folder/a.key"), "two\n")?;
        let found = |path: &str| filtered(&dir, &[path], CALL_LIMIT);
        let lock = |path: &str| Ok(Some((path.to_owned(), "lock".to_owned())));

        assert_eq!(found("folder"), lock("folder/a.key"));
        fs::write(dir.join(".gitattributes"), "")?;
        assert_eq!(found("folder"), lock("folder/a.key"), "taken away");
        assert_eq!(found("file"), Ok(None));
        fs::write(dir.join(".gitattributes"), "file filter=lock\n")?;
        assert_eq!(found("file"), lock("file"), "added");
        Ok(())
    }

    /// Without it, the file would be taken for a deleted one.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_filter_counts_for_a_name_that_is_not_utf8() -> TestResult {
        use std::os::unix::ffi::OsStrExt as _;

        let (_root, dir, _marker) = fixture()?;
        encrypting(&dir)?;
        fs::remove_file(dir.join("folder/a.key"))?;
        let name = std::ffi::OsStr::from_bytes(b"\xff.key");
        fs::write(dir.join("folder").join(name), "secret\n")?;

        let found = filtered(&dir, &["folder"], CALL_LIMIT)?;

        assert_eq!(found.map(|(_, filter)| filter), Some("lock".to_owned()));
        Ok(())
    }

    #[test]
    fn a_path_is_taken_literally_and_not_as_a_pattern() -> TestResult {
        let (_root, dir, _marker) = fixture()?;
        encrypting(&dir)?;
        // As a pattern it names `a.key` as well.
        fs::write(dir.join("folder/[ab].key"), "")?;
        fs::write(dir.join(".gitattributes"), "a.key filter=lock\n")?;
        git(&dir, &["add", ".gitattributes"])?;

        assert_eq!(
            filtered(&dir, &["folder/[ab].key"], CALL_LIMIT)?,
            None,
            "only the file of that name"
        );
        let missing = add(&dir, &[], &["folder/[a].key"], CALL_LIMIT);
        assert!(
            matches!(missing, Err(GitError::Failed { .. })),
            "{missing:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    fn fifo(file: &Path) -> TestResult {
        let made = Command::new("mkfifo")
            .arg(file)
            .stdin(Stdio::null())
            .status()?;
        assert!(made.success());
        Ok(())
    }

    /// Runs `args`, which wait on the new FIFO `waits_on`, until they are
    /// killed, and makes `lock` once they wait.
    #[cfg(unix)]
    fn killed_beside(dir: &Path, args: &[&str], waits_on: &Path, lock: &Path) -> TestResult {
        fifo(waits_on)?;
        let (file, lock) = (waits_on.to_path_buf(), lock.to_path_buf());
        let late = std::thread::spawn(move || {
            let writer = fs::File::options().write(true).open(file)?;
            fs::write(lock, "").map(|()| writer)
        });
        let killed = closed(dir, args, std::time::Duration::from_secs(3));
        late.join().map_err(|_| "the lock was not made")??;
        assert!(
            matches!(killed, Err(GitError::TimedOut { .. })),
            "{killed:?}"
        );
        fs::remove_file(waits_on)?;
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_killed_call_removes_the_locks_it_may_hold_and_no_other() -> TestResult {
        let (_root, dir, _marker) = fixture()?;
        fs::create_dir_all(dir.join(".git/info"))?;
        let index = dir.join(".git/index.lock");
        fs::write(&index, "")?;

        // One that was there before belongs to another git.
        let attributes = dir.join(".git/info/attributes");
        fs::write(dir.join("file"), "two\n")?;
        let other = dir.join(".git/HEAD.lock");
        killed_beside(&dir, &["diff"], &attributes, &other)?;
        assert!(index.exists() && other.exists());
        fs::remove_file(&index)?;
        killed_beside(&dir, &["diff"], &attributes, &index)?;
        assert!(!index.exists(), "the lock of the killed diff");
        assert!(other.exists(), "a lock diff does not take");
        Ok(())
    }

    #[test]
    fn lock_files_name_the_locks_in_the_worktrees_and_the_shared_git_directory() -> TestResult {
        let (_root, dir, _marker) = fixture()?;
        let tree = dir.with_file_name("tree");
        git(
            &dir,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "task",
                &tree.to_string_lossy(),
            ],
        )?;
        let names = |dir: &Path, subcommand: &str, args: &[&str]| -> Vec<bool> {
            let own = dir.join(".git/worktrees/tree");
            let locks = lock_files(&tree, subcommand, args);
            [
                own.join("index.lock"),
                own.join("HEAD.lock"),
                own.join("ORIG_HEAD.lock"),
                dir.join(".git/refs/heads/task.lock"),
            ]
            .iter()
            .map(|lock| {
                // The branch's lock is named through `../..`.
                locks.iter().any(|found| {
                    let folder = |file: &Path| fs::canonicalize(file.parent()?).ok();
                    found.file_name() == lock.file_name() && folder(found) == folder(lock)
                })
            })
            .collect()
        };

        let args = ["--no-deref", "refs/heads/task", "a", "b"];
        assert_eq!(names(&dir, "update-ref", &args), [false, true, false, true]);
        assert_eq!(names(&dir, "reset", &["--quiet"]), [true, true, true, true]);
        assert_eq!(
            names(&dir, "read-tree", &["a"]),
            [true, false, false, false]
        );
        assert_eq!(
            names(&dir, "update-index", &["--force-remove", "--", "a"]),
            [true, false, false, false]
        );
        // A file may be named like a call that takes the lock.
        assert!(lock_files(&tree, "ls-files", &["add", " add --intent-to-add "]).is_empty());
        assert!(lock_files::<&str>(&dir.join("none"), "add", &[]).is_empty());
        Ok(())
    }

    #[test]
    fn add_takes_more_paths_than_one_call_and_an_empty_submodule() -> TestResult {
        let (_root, dir, _marker) = fixture()?;
        let head = git(&dir, &["rev-parse", "HEAD"])?;
        let entry = format!("160000,{},gone", head.trim());
        git(&dir, &["update-index", "--add", "--cacheinfo", &entry])?;
        fs::create_dir(dir.join("gone"))?;
        let mut paths = vec!["gone".to_owned()];
        for number in 0..=super::PATHS_PER_CALL {
            let name = format!("new{number}");
            fs::write(dir.join(&name), "")?;
            paths.push(name);
        }
        add(&dir, &[], &paths, CALL_LIMIT)?;
        add::<&str>(&dir, &[], &[], CALL_LIMIT)?;
        let staged = git(&dir, &["diff", "--cached", "--name-only"])?;
        assert_eq!(staged.lines().count(), paths.len());
        Ok(())
    }

    /// The hooks and the filter are scripts of the committed tree, which
    /// `git worktree add` checks out first.
    #[test]
    fn a_closed_worktree_add_and_read_tree_run_no_smudge_filter_or_hook() -> TestResult {
        let (_root, dir, marker) = fixture()?;
        fs::write(dir.join(".gitattributes"), "file filter=mark\n")?;
        git(&dir, &["add", ".gitattributes"])?;
        git(&dir, &["commit", "--quiet", "-m", "attributes"])?;
        git(&dir, &["config", "filter.mark.smudge", &marking(&marker)])?;
        git(&dir, &["config", "filter.mark.required", "true"])?;
        hook(&dir, "post-checkout", &marker)?;
        let tree = dir.with_file_name("tree");
        let path = tree.to_string_lossy().into_owned();

        let added = closed(&dir, &["worktree", "add", "-b", "one", &path], CALL_LIMIT)?;
        assert!(added.status.success(), "{added:?}");
        fs::remove_file(tree.join("file"))?;
        let reset = closed(&tree, &["read-tree", "--reset", "-u", "HEAD"], CALL_LIMIT)?;

        assert!(reset.status.success(), "{reset:?}");
        assert_eq!(fs::read_to_string(tree.join("file"))?, "one\n");
        assert!(!marker.exists(), "a program ran");
        let path = dir.with_file_name("other").to_string_lossy().into_owned();
        git(&dir, &["worktree", "add", "--quiet", "-b", "two", &path])?;
        assert!(marker.exists(), "the programs are set up");
        Ok(())
    }

    /// What a sparse checkout leaves out is the choice of who works in it, and
    /// a Task's worktree is full.
    #[test]
    fn closed_calls_keep_a_sparse_main_checkout_and_fill_a_worktree() -> TestResult {
        let (_root, dir, _marker) = fixture()?;
        fs::create_dir(dir.join("kept"))?;
        fs::create_dir(dir.join("left"))?;
        fs::write(dir.join("kept/file"), "one\n")?;
        fs::write(dir.join("left/file"), "one\n")?;
        git(&dir, &["add", "kept", "left"])?;
        git(&dir, &["commit", "--quiet", "-m", "folders"])?;
        // A later commit changes both files, as one that lands does.
        fs::write(dir.join("kept/file"), "two\n")?;
        fs::write(dir.join("left/file"), "two\n")?;
        git(&dir, &["commit", "--quiet", "-a", "-m", "two"])?;
        git(&dir, &["branch", "later"])?;
        git(&dir, &["reset", "--quiet", "--hard", "HEAD~1"])?;
        git(&dir, &["sparse-checkout", "set", "kept"])?;
        let left_out = dir.join("left/file");
        assert!(!left_out.exists(), "the checkout is sparse");
        let tree = dir.with_file_name("tree");
        let path = tree.to_string_lossy().into_owned();
        let run = |dir: &Path, args: &[&str]| -> Result<String, Box<dyn Error>> {
            let output = closed(dir, args, CALL_LIMIT)?;
            assert!(output.status.success(), "{args:?}: {output:?}");
            Ok(String::from_utf8(output.stdout)?)
        };
        let add = ["worktree", "add", "--no-checkout", "-b", "task", &path];
        run(&dir, &add)?;
        let patterns = dir.join(".git/worktrees/tree/info/sparse-checkout");
        assert!(!patterns.exists(), "it got the patterns of the main one");
        run(&tree, &["read-tree", "--reset", "-u", "HEAD"])?;
        let main_is_clean = |step: &str| -> TestResult {
            assert!(!left_out.exists(), "{step} wrote it");
            assert_eq!(run(&dir, &["diff", "--name-only", "HEAD"])?, "", "{step}");
            assert_eq!(git(&dir, &["status", "--porcelain"])?, "", "{step}");
            Ok(())
        };
        main_is_clean("making a worktree")?;
        run(&dir, &["read-tree", "--empty"])?;
        run(&dir, &["reset", "--quiet"])?;
        main_is_clean("a new index")?;
        run(&dir, &["read-tree", "-m", "-u", "HEAD", "later"])?;
        run(&dir, &["update-ref", "HEAD", "later"])?;
        main_is_clean("another commit")?;
        assert_eq!(fs::read_to_string(dir.join("kept/file"))?, "two\n");

        assert!(tree.join("left/file").is_file(), "the worktree is full");
        assert!(tree.join("kept/file").is_file());
        fs::remove_file(tree.join("left/file"))?;
        run(&tree, &["read-tree", "--empty"])?;
        run(&tree, &["reset", "--quiet"])?;
        assert_eq!(run(&tree, &["diff", "--name-only"])?, "left/file\n");
        Ok(())
    }

    #[test]
    fn a_closed_read_tree_starts_no_git_in_a_submodule() -> TestResult {
        let (_root, dir, marker) = fixture()?;
        let sub = dir.join("sub");
        repository(&sub)?;
        fs::write(sub.join(".gitattributes"), "* filter=inner\n")?;
        git(&sub, &["add", ".gitattributes"])?;
        git(&sub, &["commit", "--quiet", "-m", "attributes"])?;
        fs::write(
            dir.join(".gitmodules"),
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./x\n",
        )?;
        git(&dir, &["add", ".gitmodules", "sub"])?;
        git(&dir, &["commit", "--quiet", "-m", "submodule"])?;
        git(&dir, &["config", "submodule.sub.active", "true"])?;
        git(&dir, &["config", "submodule.recurse", "true"])?;
        fs::write(sub.join("file"), "two\n")?;
        git(&sub, &["commit", "--quiet", "-a", "-m", "two"])?;
        git(&sub, &["config", "filter.inner.smudge", &marking(&marker)])?;
        let reset = ["read-tree", "--reset", "-u", "HEAD"];

        assert!(closed(&dir, &reset, CALL_LIMIT)?.status.success());

        assert!(!marker.exists(), "git ran in the submodule");
        git(&dir, &reset)?;
        assert!(marker.exists(), "git does start there");
        Ok(())
    }

    /// The operator's ignore file must be in the environment of the process,
    /// so the test runs itself again, once for each place that names one.
    #[test]
    fn closed_calls_do_not_apply_the_ignore_file_of_the_operator() -> TestResult {
        const PLACE: &str = "EAWF_TEST_IGNORE_FILE";
        if let Some(place) = std::env::var_os(PLACE) {
            return ignore_file_named_by(&place.to_string_lossy());
        }
        for place in ["global", "default", "system"] {
            let home = tempfile::tempdir()?;
            let rules = home.path().join("rules");
            let config = home.path().join("config");
            fs::create_dir_all(config.join("git"))?;
            fs::write(&rules, "hidden\n")?;
            let mut system = home.path().join("none");
            if place == "default" {
                fs::copy(&rules, config.join("git").join("ignore"))?;
            } else {
                let file = home.path().join(if place == "global" {
                    ".gitconfig"
                } else {
                    "system"
                });
                let (named, rules) = (file.to_string_lossy(), rules.to_string_lossy());
                git(
                    home.path(),
                    &["config", "--file", &named, "core.excludesFile", &rules],
                )?;
                if place == "system" {
                    system = file;
                }
            }
            let output = Command::new(std::env::current_exe()?)
                .args([
                    "closed::tests::closed_calls_do_not_apply_the_ignore_file_of_the_operator",
                    "--exact",
                    "--nocapture",
                ])
                .env("HOME", home.path())
                .env("XDG_CONFIG_HOME", &config)
                .env("GIT_CONFIG_SYSTEM", &system)
                .env_remove("GIT_CONFIG_GLOBAL")
                .env_remove("GIT_CONFIG_NOSYSTEM")
                .env(PLACE, place)
                .stdin(Stdio::null())
                .output()?;
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success() && text.contains("1 passed"),
                "{place}: {text}{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        Ok(())
    }

    /// Checks what closed calls make of files named `hidden`, which the ignore
    /// file at `place` hides from the git of this process.
    fn ignore_file_named_by(place: &str) -> TestResult {
        let (_root, dir, _marker) = fixture()?;
        let untracked = || -> Result<String, Box<dyn Error>> {
            let args = ["ls-files", "--others", "--exclude-standard"];
            Ok(String::from_utf8(closed(&dir, &args, CALL_LIMIT)?.stdout)?)
        };
        fs::write(dir.join("hidden"), "one\n")?;
        let plain = Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args(["ls-files", "--others", "--exclude-standard"])
            .stdin(Stdio::null())
            .output()?;
        assert!(plain.status.success() && plain.stdout.is_empty(), "{place}");
        if place == "system" {
            assert_eq!(untracked()?, "", "a worker's git reads this one too");
            return Ok(());
        }

        assert_eq!(untracked()?, "hidden\n", "{place}");
        git(&dir, &["config", "filter.lock.clean", "cat"])?;
        fs::write(dir.join(".git/info/attributes"), "hidden filter=lock\n")?;
        assert_eq!(
            filtered(&dir, &["hidden"], CALL_LIMIT)?,
            Some(("hidden".to_owned(), "lock".to_owned()))
        );
        add(&dir, &[], &["hidden"], CALL_LIMIT)?;
        assert_eq!(git(&dir, &["diff", "--cached", "--name-only"])?, "hidden\n");
        repository(&dir.join("folder").join("hidden"))?;
        assert_eq!(
            add(&dir, &[], &["folder"], CALL_LIMIT),
            Err(GitError::Nested {
                path: "folder/hidden".to_owned()
            })
        );
        fs::remove_dir_all(dir.join("folder"))?;

        // What the repository itself ignores stays hidden.
        for name in ["by-file", "by-exclude", "by-setting"] {
            fs::write(dir.join(name), "")?;
        }
        fs::write(dir.join(".gitignore"), "/by-file\n/.gitignore\n")?;
        fs::write(dir.join(".git/info/exclude"), "/by-exclude\n")?;
        assert_eq!(untracked()?, "by-setting\n");
        let rules = dir.join(".git").join("rules");
        fs::write(&rules, "/by-setting\n")?;
        git(
            &dir,
            &["config", "core.excludesFile", &rules.to_string_lossy()],
        )?;
        assert_eq!(untracked()?, "");
        Ok(())
    }

    #[test]
    fn a_configured_hook_is_turned_off_by_name() -> TestResult {
        let (_root, dir, _marker) = fixture()?;
        git(&dir, &["config", "hook.Mark.One.command", "false"])?;
        git(&dir, &["config", "hook.jobs", "2"])?;
        let off = Drivers::read(&dir, CALL_LIMIT)?.off();
        let wanted: OsString = "hook.Mark.One.enabled=false".into();
        assert!(off.contains(&wanted), "{off:?}");
        assert!(!off.contains(&"hook.jobs.enabled=false".into()));
        Ok(())
    }

    /// Runs the hooks defined in the configuration, which git has since
    /// 2.54; an older one runs none, and the test then proves nothing.
    #[test]
    fn a_closed_update_ref_runs_no_configured_hook() -> TestResult {
        let (_root, dir, marker) = fixture()?;
        git(&dir, &["config", "hook.mark.command", &marking(&marker)])?;
        git(
            &dir,
            &["config", "hook.mark.event", "reference-transaction"],
        )?;
        let args = ["update-ref", "refs/heads/new", "HEAD"];
        assert!(closed(&dir, &args, CALL_LIMIT)?.status.success());
        assert!(!marker.exists(), "the hook ran");
        Ok(())
    }

    #[test]
    fn closed_refuses_a_subcommand_it_does_not_know_and_a_name_it_cannot_turn_off() -> TestResult {
        let (_root, dir, _marker) = fixture()?;
        for args in [&["add", "file"][..], &["status"], &[]] {
            let refused = closed(&dir, args, CALL_LIMIT);
            assert!(
                matches!(refused, Err(GitError::Program { .. })),
                "{refused:?}"
            );
        }
        git(&dir, &["config", "filter.a=b.clean", "false"])?;
        let refused = closed(&dir, &["reset", "--quiet"], CALL_LIMIT);
        assert!(
            matches!(&refused, Err(GitError::Program { what }) if what == "filter.a=b"),
            "{refused:?}"
        );
        Ok(())
    }

    /// git warns of a file it cannot open and prints what the others hold,
    /// so a filter would stay on. A folder in its place cannot be read.
    #[test]
    fn closed_refuses_to_run_when_the_filters_cannot_all_be_read() -> TestResult {
        for lost in ["config", "config.worktree"] {
            let (_root, dir, _marker) = fixture()?;
            git(&dir, &["config", "filter.mark.clean", "cat"])?;
            git(&dir, &["config", "extensions.worktreeConfig", "true"])?;
            let file = dir.join(".git").join(lost);
            if file.exists() {
                fs::remove_file(&file)?;
            }
            fs::create_dir(&file)?;

            let read = super::Drivers::read(&dir, CALL_LIMIT).map(|read| read.filters);

            assert!(
                matches!(&read, Err(GitError::Failed { stderr, .. }) if stderr.contains(lost)),
                "{lost}: {read:?}"
            );
            assert!(closed(&dir, &["ls-files"], CALL_LIMIT).is_err(), "{lost}");
        }
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_closed_call_that_waits_on_the_worktree_is_killed_at_its_limit() -> TestResult {
        let (_root, dir, _marker) = fixture()?;
        let made = Command::new("mkfifo")
            .arg(dir.join(".gitignore"))
            .stdin(Stdio::null())
            .status()?;
        assert!(made.success());
        fs::write(dir.join("new"), "new\n")?;
        let limit = std::time::Duration::from_secs(1);
        let refused = add(&dir, &[], &["new"], limit);
        assert!(
            matches!(refused, Err(GitError::TimedOut { seconds: 1, .. })),
            "{refused:?}"
        );
        Ok(())
    }
}
