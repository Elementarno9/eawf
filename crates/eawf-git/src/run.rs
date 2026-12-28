//! The one place this crate starts `git`.

use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use eawf_platform::tree::ProcessTree;

/// How long a git call on a worktree a Run works in may take. The Run can
/// put a FIFO where git opens a file, which git then waits on without end.
pub const CALL_LIMIT: Duration = Duration::from_secs(60);

/// How often a git call whose output ended is asked whether it exited.
const EXIT_POLL: Duration = Duration::from_millis(1);

/// The waits before a call that could not read its configuration runs again.
const CONFIG_WAITS: [Duration; 5] = [
    Duration::from_millis(10),
    Duration::from_millis(20),
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
];

/// How long a call waits for the lock another program holds on the
/// configuration file it writes, unless its own limit is shorter.
const LOCK_LIMIT: Duration = Duration::from_secs(5);

/// The waits before such a call runs again. Together with the runs between
/// them they end just before [`LOCK_LIMIT`].
const LOCK_WAITS: [Duration; 12] = [
    Duration::from_millis(10),
    Duration::from_millis(20),
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(300),
    Duration::from_millis(400),
    Duration::from_millis(500),
    Duration::from_millis(600),
    Duration::from_millis(700),
    Duration::from_millis(800),
    Duration::from_millis(900),
];

/// The status git exits with when it dies.
const DIED: i32 = 128;

/// Why a git call failed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GitError {
    /// The program could not be started.
    #[error("cannot run git: {detail}")]
    Spawn {
        /// The operating system's message.
        detail: String,
    },
    /// git ran and exited other than as the call expects.
    #[error("git {command} exited with {status}: {stderr}")]
    Failed {
        /// The arguments after `-C <dir>`, joined by spaces.
        command: String,
        /// The exit status; `signal` when a signal ended git.
        status: String,
        /// git's standard error, trimmed.
        stderr: String,
    },
    /// git ran past its time limit and was killed with every program it
    /// started.
    #[error("git {command} did not end within {seconds} s and was killed")]
    TimedOut {
        /// The arguments after `-C <dir>`, joined by spaces.
        command: String,
        /// The limit, in seconds.
        seconds: u64,
        /// Whether git and every program it started are known to be gone.
        /// One that waits on a disk can outlive the kill.
        gone: bool,
    },
    /// The call could start a program other than git on a Run's worktree,
    /// and git cannot be told not to.
    #[error("git cannot be kept from starting a program through {what:?}")]
    Program {
        /// The configured name, as `filter.<name>`, or the call.
        what: String,
    },
    /// A path to add is or holds a repository of its own, in which git would
    /// start another git under that repository's configuration.
    #[error("{path} is a git repository of its own, which the hub does not add")]
    Nested {
        /// The repository, relative to the worktree.
        path: String,
    },
}

/// What one git call gave back.
pub(crate) struct Output {
    /// The exit status; `None` when a signal ended git.
    pub(crate) status: Option<i32>,
    /// Standard output, decoded lossily.
    pub(crate) stdout: String,
    /// Standard error, decoded lossily and trimmed.
    pub(crate) stderr: String,
}

/// Runs `git -C <dir> <args>` with standard input closed and returns what
/// it gave back, whatever its status. Never for a worktree a Run works in,
/// which [`crate::closed()`] is for.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when a read of the configuration missed a file, as
/// [`past_a_busy_config`] says.
pub(crate) fn output<I, S>(dir: &Path, args: I) -> Result<Output, GitError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<S> = args.into_iter().collect();
    let mut call = git(dir, &args);
    call.stdin(Stdio::null());
    let output = past_a_busy_config(&args, Duration::MAX, || {
        call.output().map_err(|error| spawn_failed(&error))
    })?;
    Ok(decoded(&output))
}

/// Returns the command `git -C <dir> <args>`.
fn git<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Command {
    let mut git = eawf_layout::process::command("git");
    // [`config_refused`] knows git's own words. The programs git starts keep
    // the locale but for the language of their messages.
    #[cfg(windows)]
    git.env("LANGUAGE", "C");
    // So do [`missed_a_file`] and [`config_locked`], on every system. A
    // `git config` starts no program.
    if is_config(args) {
        git.env("LC_ALL", "C");
    }
    git.arg("-C").arg(dir).args(args);
    git
}

/// Whether `args` are those of a `git config`.
fn is_config<S: AsRef<OsStr>>(args: &[S]) -> bool {
    args.first().is_some_and(|arg| arg.as_ref() == "config")
}

/// Whether `args` are those of a `git config` that prints settings.
fn reads_config<S: AsRef<OsStr>>(args: &[S]) -> bool {
    let is_get = |arg: &S| arg.as_ref().as_encoded_bytes().starts_with(b"--get");
    is_config(args) && args.iter().any(is_get)
}

/// Runs `call`, the git call of `args` that has `limit`, as
/// [`past_a_replaced_config`], and again while [`config_locked`], for at most
/// [`LOCK_LIMIT`]. The lock is never removed, as its holder may live.
///
/// Returns what the last run gave back.
///
/// # Errors
///
/// As [`past_a_replaced_config`].
fn past_a_busy_config<S: AsRef<OsStr>>(
    args: &[S],
    limit: Duration,
    mut call: impl FnMut() -> Result<std::process::Output, GitError>,
) -> Result<std::process::Output, GitError> {
    let started = Instant::now();
    let locked = |output: &std::process::Output| config_locked(args, output);
    repeated(&LOCK_WAITS, limit.min(LOCK_LIMIT), locked, || {
        let left = limit.saturating_sub(started.elapsed());
        past_a_replaced_config(args, left, &mut call)
    })
}

/// Runs `call`, the git call of `args` that has `limit`, on Windows as
/// [`repeated`]. Another git replaces a configuration file by a rename, and
/// Windows refuses who opens the file at that instant, and the rename while
/// another has the file open. Elsewhere neither is refused, so a file that
/// cannot be read or written stays so.
///
/// # Errors
///
/// As `call`, and [`GitError::Failed`] on every system when `args` read the
/// configuration and [`missed_a_file`]: what the missing file sets must not
/// pass for not set.
fn past_a_replaced_config<S: AsRef<OsStr>>(
    args: &[S],
    limit: Duration,
    call: impl FnMut() -> Result<std::process::Output, GitError>,
) -> Result<std::process::Output, GitError> {
    let waits: &[Duration] = if cfg!(windows) { &CONFIG_WAITS } else { &[] };
    let missed = |output: &std::process::Output| reads_config(args) && missed_a_file(output);
    let refused = |output: &std::process::Output| {
        config_refused(output) || missed(output) || write_refused(args, output)
    };
    let output = repeated(waits, limit, refused, call)?;
    if missed(&output) {
        return Err(failed(args, &decoded(&output)));
    }
    Ok(output)
}

/// Runs `call`, and again after each of `waits` while its output is `refused`
/// and `limit` has not passed. This is safe for every command that dies as
/// [`config_refused`] says, as git reads its configuration before it changes
/// anything, for one that only reads, and for one [`write_refused`] or
/// [`config_locked`] is true of.
///
/// Returns what the last run gave back.
///
/// # Errors
///
/// As `call`.
fn repeated(
    waits: &[Duration],
    limit: Duration,
    refused: impl Fn(&std::process::Output) -> bool,
    mut call: impl FnMut() -> Result<std::process::Output, GitError>,
) -> Result<std::process::Output, GitError> {
    let started = Instant::now();
    for wait in waits {
        let output = call()?;
        if !refused(&output) || started.elapsed().saturating_add(*wait) >= limit {
            return Ok(output);
        }
        std::thread::sleep(*wait);
    }
    call()
}

/// Whether `output` is of a `git config` that warned of a file it could not
/// open. git goes on without it, whatever the reason: it prints what the other
/// files set and exits 0, or 1 when they set nothing. It gives no warning of a
/// missing file, nor of one of the user's that its mode forbids to read, which
/// every git call passes over.
fn missed_a_file(output: &std::process::Output) -> bool {
    String::from_utf8_lossy(&output.stderr)
        .lines()
        .any(|line| line.starts_with("warning: unable to access '"))
}

/// Whether `output` is of a git that died because it was not permitted to
/// open a configuration file. It then printed nothing else: where there is
/// more, git had begun its work, or a hook, a filter or a git it started
/// wrote it.
fn config_refused(output: &std::process::Output) -> bool {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let lines: Vec<&str> = stderr.lines().collect();
    let denied = |line: &str, kind: &str| {
        line.strip_prefix(kind)
            .and_then(|line| line.strip_prefix(": unable to access '"))
            .is_some_and(|line| line.ends_with("': Permission denied"))
    };
    let Some((last, before)) = lines.split_last() else {
        return false;
    };
    let unknown = "fatal: unknown error occurred while reading the configuration files";
    output.status.code() == Some(DIED)
        && output.stdout.is_empty()
        && before.iter().all(|line| denied(line, "warning"))
        && (denied(last, "fatal") || (*last == unknown && !before.is_empty()))
}

/// Whether `output` is of the `git config` call `args` that was not permitted
/// to lock (255), read (3) or replace (4) the file it writes. The file is then
/// as it was, and no lock is left. A malformed file has status 3 too, and the
/// lock of another writer 255, both without these words.
fn write_refused<S: AsRef<OsStr>>(args: &[S], output: &std::process::Output) -> bool {
    is_config(args)
        && matches!(output.status.code(), Some(3 | 4 | 255))
        && String::from_utf8_lossy(&output.stderr)
            .lines()
            .any(|line| line.ends_with(": Permission denied"))
}

/// Whether `output` is of the `git config` call `args` that found the file it
/// writes locked by another program. git takes that lock before it changes
/// anything. Another command that prints these words may have changed
/// something by then: `git worktree add` writes the configuration after it
/// made the branch.
fn config_locked<S: AsRef<OsStr>>(args: &[S], output: &std::process::Output) -> bool {
    is_config(args)
        && output.status.code() == Some(255)
        && String::from_utf8_lossy(&output.stderr).lines().any(|line| {
            line.starts_with("error: could not lock config file ")
                && line.ends_with(": File exists")
        })
}

/// Decodes what a call gave back.
pub(crate) fn decoded(output: &std::process::Output) -> Output {
    Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    }
}

fn spawn_failed(error: &std::io::Error) -> GitError {
    GitError::Spawn {
        detail: error.to_string(),
    }
}

/// Runs `git -C <dir> <args>` with the standard input `input`, or none,
/// for at most `limit`, after which git and every program it started are killed.
///
/// Returns what it gave back, whatever its status.
///
/// # Errors
///
/// As [`output`], and [`GitError::TimedOut`] when `limit` passed before it
/// ended; it says whether all of them are gone.
pub(crate) fn within<S: AsRef<OsStr>>(
    dir: &Path,
    args: &[S],
    limit: Duration,
    input: Option<&File>,
) -> Result<std::process::Output, GitError> {
    let deadline = Instant::now() + limit;
    past_a_busy_config(args, limit, || once(dir, args, (limit, deadline), input))
}

/// One run of [`within`], whose `limit` ends at `deadline`.
///
/// # Errors
///
/// As [`within`].
fn once<S: AsRef<OsStr>>(
    dir: &Path,
    args: &[S],
    (limit, deadline): (Duration, Instant),
    input: Option<&File>,
) -> Result<std::process::Output, GitError> {
    let input = match input {
        // The copy shares the lock the file is under.
        Some(file) => Stdio::from(file.try_clone().map_err(|error| spawn_failed(&error))?),
        None => Stdio::null(),
    };
    let mut call = git(dir, args);
    call.stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut tree = ProcessTree::spawn(&mut call).map_err(|error| spawn_failed(&error))?;
    let child = tree.child();
    // Both are read at the same time, as git stops while either is full.
    let stdout = collected(child.stdout.take());
    let stderr = collected(child.stderr.take());
    let mut ended = || {
        let left = || deadline.saturating_duration_since(Instant::now());
        let stdout = stdout.recv_timeout(left()).ok()?;
        let stderr = stderr.recv_timeout(left()).ok()?;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    return Some(std::process::Output {
                        status,
                        stdout,
                        stderr,
                    });
                }
                Ok(None) if !left().is_zero() => std::thread::sleep(EXIT_POLL),
                Ok(None) | Err(_) => return None,
            }
        }
    };
    if let Some(output) = ended() {
        return Ok(output);
    }
    // What git did not finish stays unfinished whether or not the kill
    // succeeds, and the caller learns both.
    let gone = tree.kill().is_ok();
    Err(GitError::TimedOut {
        command: joined(args),
        seconds: limit.as_secs(),
        gone,
    })
}

/// Reads `pipe` to its end on a thread of its own, which outlives a killed
/// git only while a program that left git's process tree holds the pipe.
fn collected(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (send, collected) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            // What was read before an error stands, as git's status decides.
            let _ = pipe.read_to_end(&mut bytes);
        }
        let _ = send.send(bytes);
    });
    collected
}

/// [`output`] on a worktree a Run works in, for at most [`CALL_LIMIT`].
///
/// # Errors
///
/// As [`within`].
pub(crate) fn bounded<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<Output, GitError> {
    within(dir, args, CALL_LIMIT, None).map(|output| decoded(&output))
}

/// Runs `git -C <dir> <args>` and returns its standard output.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when it exits other than 0.
pub(crate) fn checked<S: AsRef<OsStr>>(dir: &Path, args: &[S]) -> Result<String, GitError> {
    success(args, output(dir, args)?)
}

/// Returns the standard output of the call of `args` that gave `output`.
///
/// # Errors
///
/// Returns [`GitError::Failed`] when it exited other than 0.
pub(crate) fn success<S: AsRef<OsStr>>(args: &[S], output: Output) -> Result<String, GitError> {
    if output.status == Some(0) {
        return Ok(output.stdout);
    }
    Err(failed(args, &output))
}

/// Builds the [`GitError::Failed`] of a call that gave `output`.
pub(crate) fn failed<S: AsRef<OsStr>>(args: &[S], output: &Output) -> GitError {
    GitError::Failed {
        command: joined(args),
        status: output
            .status
            .map_or_else(|| "signal".to_owned(), |code| code.to_string()),
        stderr: output.stderr.clone(),
    }
}

/// Joins `args` by spaces, as an error names them.
pub(crate) fn joined<S: AsRef<OsStr>>(args: &[S]) -> String {
    args.iter()
        .map(|arg| arg.as_ref().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::error::Error;
    use std::fs;
    use std::path::Path;
    use std::process::{Output, Stdio};
    use std::time::{Duration, Instant};

    use super::{
        CALL_LIMIT, CONFIG_WAITS, GitError, LOCK_LIMIT, LOCK_WAITS, config_locked, config_refused,
        git, missed_a_file, past_a_busy_config, reads_config, repeated, within, write_refused,
    };

    /// A repository whose configuration no git can open until this is
    /// dropped.
    struct Unreadable {
        #[cfg(unix)]
        config: std::path::PathBuf,
        #[cfg(windows)]
        _held: fs::File,
    }

    impl Unreadable {
        fn new(dir: &Path) -> Result<Self, Box<dyn Error>> {
            let made = within(dir, &["init", "--quiet"], CALL_LIMIT, None)?;
            assert!(made.status.success(), "{made:?}");
            let config = dir.join(".git").join("config");
            #[cfg(unix)]
            {
                set_mode(&config, 0)?;
                Ok(Self { config })
            }
            // Open and shared with nobody, it is refused like a file that is
            // being replaced.
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt as _;
                let held = fs::File::options().read(true).share_mode(0).open(config)?;
                Ok(Self { _held: held })
            }
        }
    }

    #[cfg(unix)]
    impl Drop for Unreadable {
        fn drop(&mut self) {
            let _ = set_mode(&self.config, 0o600);
        }
    }

    #[cfg(unix)]
    fn set_mode(file: &Path, mode: u32) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(file, fs::Permissions::from_mode(mode))
    }

    /// Has the HEAD of `dir` name the branch `made`, with one git call.
    fn branch(dir: &Path) -> Result<Output, GitError> {
        git(dir, &["symbolic-ref", "HEAD", "refs/heads/made"])
            .env("LANGUAGE", "C")
            .stdin(Stdio::null())
            .output()
            .map_err(|error| super::spawn_failed(&error))
    }

    /// What a git that exited with `code` and printed `stderr` gave back.
    fn printed(code: u8, stderr: &str) -> Output {
        #[cfg(unix)]
        let status = std::os::unix::process::ExitStatusExt::from_raw(i32::from(code) << 8);
        #[cfg(windows)]
        let status = std::os::windows::process::ExitStatusExt::from_raw(u32::from(code));
        Output {
            status,
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn only_a_git_that_died_of_a_refused_configuration_is_run_again() {
        let warning = "warning: unable to access 'C:/abc/.git/config': Permission denied\n";
        let unknown = "fatal: unknown error occurred while reading the configuration files\n";
        let fatal = "fatal: unable to access '.git/config': Permission denied\n";
        for died in [
            format!("{warning}{unknown}"),
            format!("{warning}{warning}{unknown}"),
            format!("{warning}{fatal}"),
            fatal.to_owned(),
        ] {
            assert!(config_refused(&printed(128, &died)), "{died}");
            assert!(!config_refused(&printed(0, &died)), "it did its work");
            assert!(!config_refused(&printed(255, &died)), "{died}");
            let begun = format!("Preparing worktree (new branch 'made')\n{died}");
            assert!(!config_refused(&printed(128, &begun)), "{begun}");
            let mut answered = printed(128, &died);
            answered.stdout = b"one\n".to_vec();
            assert!(!config_refused(&answered), "it had begun to answer");
        }
        for other in [
            "",
            warning,
            unknown,
            "fatal: not a git repository (or any of the parent directories): .git\n",
            "fatal: unable to access '.git/config': Input/output error\n",
            "fatal: bad config line 1 in file .git/config\n",
            "fatal: Unable to create '.git/index.lock': Permission denied\n",
        ] {
            assert!(!config_refused(&printed(128, other)), "{other}");
        }
    }

    #[test]
    fn a_call_that_did_not_die_of_its_configuration_runs_once() -> Result<(), Box<dyn Error>> {
        for output in [printed(0, ""), printed(128, "fatal: bad object made\n")] {
            let runs = Cell::new(0);
            repeated(&CONFIG_WAITS, CALL_LIMIT, config_refused, || {
                runs.set(runs.get() + 1);
                Ok(output.clone())
            })?;
            assert_eq!(runs.get(), 1, "{output:?}");
        }
        Ok(())
    }

    #[test]
    fn a_call_goes_on_once_its_configuration_can_be_read() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let mut unreadable = Some(Unreadable::new(dir.path())?);
        let mut refused = 0;

        let made = repeated(&CONFIG_WAITS, CALL_LIMIT, config_refused, || {
            let output = branch(dir.path())?;
            refused += u32::from(config_refused(&output));
            if refused == 2 {
                unreadable.take();
            }
            Ok(output)
        })?;

        assert!(made.status.success(), "{made:?}");
        assert_eq!(refused, 2);
        let head = fs::read_to_string(dir.path().join(".git").join("HEAD"))?;
        assert_eq!(head.trim_end(), "ref: refs/heads/made");
        Ok(())
    }

    #[test]
    fn a_warning_of_a_file_spoils_a_read_whatever_else_git_says() {
        let warning = "warning: unable to access 'C:/abc/.git/config': Permission denied\n";
        for code in [0, 1] {
            let mut partial = printed(code, &format!("hint: more\n{warning}hint: more\n"));
            partial.stdout = b"https://a.example/r\n".to_vec();
            assert!(missed_a_file(&partial), "{code}");
            assert!(!missed_a_file(&printed(code, "hint: more\n")), "{code}");
        }
        assert!(reads_config(&["config", "--null", "--get-regexp", "^a"]));
        // One that writes has done its work when it exits 0.
        assert!(!reads_config(&["config", "--local", "--unset-all", "a.b"]));
        assert!(!reads_config(&["ls-remote", "--get-url", "origin"]));
    }

    #[test]
    fn only_a_write_of_the_configuration_that_changed_nothing_is_run_again() {
        let write = ["config", "--local", "--unset-all", "a.b"];
        let warning = "warning: unable to access '.git/config': Permission denied";
        for (code, stderr) in [
            (
                255,
                "error: could not lock config file .git/config: Permission denied",
            ),
            (3, "error: opening .git/config: Permission denied"),
            (
                3,
                &format!("{warning}\nerror: invalid config file .git/config"),
            ),
            (
                4,
                "error: could not write config file .git/config: Permission denied",
            ),
        ] {
            let refused = printed(code, stderr);
            assert!(write_refused(&write, &refused), "{stderr}");
            assert!(!write_refused(&["worktree", "add"], &refused), "{stderr}");
        }
        for (code, stderr) in [
            // It has done its work.
            (0, warning),
            (3, "error: invalid config file .git/config"),
            (
                255,
                "error: could not lock config file .git/config: File exists",
            ),
            (5, ""),
        ] {
            assert!(!write_refused(&write, &printed(code, stderr)), "{stderr}");
        }
    }

    /// A folder in which no file can be made refuses git its lock.
    #[cfg(unix)]
    #[test]
    fn a_refused_write_of_the_configuration_is_made_once_it_can_be() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let made = within(dir.path(), &["init", "--quiet"], CALL_LIMIT, None)?;
        assert!(made.status.success(), "{made:?}");
        let folder = dir.path().join(".git");
        let args = ["config", "--local", "--replace-all", "abc.setting", "one"];
        set_mode(&folder, 0o500)?;
        let mut refused = 0;

        let written = repeated(
            &CONFIG_WAITS,
            CALL_LIMIT,
            |output| write_refused(&args, output),
            || {
                let output = git(dir.path(), &args)
                    .output()
                    .map_err(|error| super::spawn_failed(&error))?;
                refused += u32::from(write_refused(&args, &output));
                if refused == 2 {
                    let _ = set_mode(&folder, 0o700);
                }
                Ok(output)
            },
        );
        set_mode(&folder, 0o700)?;

        assert!(written?.status.success());
        assert_eq!(refused, 2);
        let read = super::output(dir.path(), ["config", "--get", "abc.setting"])?;
        assert_eq!(read.stdout, "one\n");
        Ok(())
    }

    /// A folder cannot be opened as a file, whatever the rights.
    #[test]
    fn a_read_that_misses_a_file_is_an_error_and_not_a_missing_setting()
    -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let made = within(dir.path(), &["init", "--quiet"], CALL_LIMIT, None)?;
        assert!(made.status.success(), "{made:?}");
        let args = ["config", "--get", "abc.setting"];
        assert_eq!(super::output(dir.path(), args)?.status, Some(1), "not set");
        let config = dir.path().join(".git").join("config");
        fs::remove_file(&config)?;
        fs::create_dir(&config)?;

        for read in [
            super::output(dir.path(), args),
            super::bounded(dir.path(), &args),
        ] {
            let read = read.map(|output| output.status);
            assert!(
                matches!(&read, Err(GitError::Failed { status, stderr, .. })
                    if status == "1" && stderr.contains("unable to access")),
                "{read:?}"
            );
        }

        let mut missed = 0;
        let read = repeated(&CONFIG_WAITS, CALL_LIMIT, missed_a_file, || {
            let output = git(dir.path(), &args)
                .output()
                .map_err(|error| super::spawn_failed(&error))?;
            missed += u32::from(missed_a_file(&output));
            if missed == 2 {
                let _ = fs::remove_dir(&config);
                let _ = fs::write(&config, "[abc]\n\tsetting = one\n");
            }
            Ok(output)
        })?;
        assert_eq!((missed, &read.stdout[..]), (2, &b"one\n"[..]));
        Ok(())
    }

    #[test]
    fn a_configuration_that_stays_unreadable_fails_in_time_with_gits_words()
    -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let _unreadable = Unreadable::new(dir.path())?;
        let runs = Cell::new(0);
        let call = || {
            runs.set(runs.get() + 1);
            branch(dir.path())
        };

        let failed = repeated(&CONFIG_WAITS, CALL_LIMIT, config_refused, call)?;

        assert_eq!(runs.replace(0), CONFIG_WAITS.len() + 1);
        assert_eq!(failed.status.code(), Some(128), "{failed:?}");
        let text = String::from_utf8_lossy(&failed.stderr).into_owned();
        assert!(text.contains(".git/config': Permission denied"), "{text}");

        // A wait that would pass the limit does not begin.
        let started = Instant::now();
        let failed = repeated(&[CALL_LIMIT], Duration::from_secs(1), config_refused, call)?;
        assert!(started.elapsed() < CALL_LIMIT / 2);
        assert_eq!((runs.get(), failed.status.code()), (1, Some(128)));
        Ok(())
    }

    /// The whole way of both kinds of call, which run again on Windows alone.
    #[cfg(windows)]
    #[test]
    fn a_call_outlives_a_configuration_that_is_being_replaced() -> Result<(), Box<dyn Error>> {
        let args = ["symbolic-ref", "HEAD", "refs/heads/made"];
        for bounded in [true, false] {
            let dir = tempfile::tempdir()?;
            let unreadable = Unreadable::new(dir.path())?;
            let freed = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(60));
                drop(unreadable);
            });

            let made = if bounded {
                super::bounded(dir.path(), &args)?
            } else {
                super::output(dir.path(), args)?
            };

            assert!(freed.join().is_ok());
            assert_eq!(made.status, Some(0), "{}", made.stderr);
        }
        Ok(())
    }

    /// git reads a file that is shared for reading and cannot replace it. It
    /// tries for less than a tenth of a second itself.
    #[cfg(windows)]
    #[test]
    fn a_write_outlives_a_reader_of_the_configuration() -> Result<(), Box<dyn Error>> {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempfile::tempdir()?;
        let made = within(dir.path(), &["init", "--quiet"], CALL_LIMIT, None)?;
        assert!(made.status.success(), "{made:?}");
        let args = ["config", "--local", "--replace-all", "abc.setting", "one"];
        let reader = fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(dir.path().join(".git").join("config"))?;
        let once = git(dir.path(), &args).output()?;
        assert!(write_refused(&args, &once), "{once:?}");
        let freed = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            drop(reader);
        });

        let written = super::output(dir.path(), args)?;

        assert!(freed.join().is_ok());
        assert_eq!(written.status, Some(0), "{}", written.stderr);
        Ok(())
    }

    /// The setting the tests of a held configuration lock write.
    const SET: [&str; 5] = ["config", "--local", "--replace-all", "abc.setting", "one"];

    /// Makes a repository in `dir` whose configuration another program has
    /// locked. Returns the lock.
    fn locked(dir: &Path) -> Result<std::path::PathBuf, Box<dyn Error>> {
        let made = within(dir, &["init", "--quiet"], CALL_LIMIT, None)?;
        assert!(made.status.success(), "{made:?}");
        let lock = dir.join(".git").join("config.lock");
        fs::write(&lock, "theirs")?;
        Ok(lock)
    }

    #[test]
    fn config_lock_released_after_one_second_lets_the_call_succeed() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let lock = locked(dir.path())?;
        let started = Instant::now();
        let freed = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            fs::remove_file(lock)
        });

        let written = super::output(dir.path(), SET)?;

        assert_eq!(written.status, Some(0), "{}", written.stderr);
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert!(freed.join().is_ok_and(|removed| removed.is_ok()));
        let read = super::output(dir.path(), ["config", "--get-all", "abc.setting"])?;
        assert_eq!(read.stdout, "one\n");
        Ok(())
    }

    #[test]
    fn config_lock_that_stays_fails_in_the_callers_time_with_gits_words()
    -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let lock = locked(dir.path())?;
        // Far less than the hub waits for a lock where the caller has time.
        let limit = Duration::from_secs(1);
        let started = Instant::now();

        let refused = past_a_busy_config(&SET, limit, || {
            git(dir.path(), &SET)
                .output()
                .map_err(|error| super::spawn_failed(&error))
        })?;

        assert!(started.elapsed() >= Duration::from_millis(100), "it waited");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(refused.status.code(), Some(255), "{refused:?}");
        let text = String::from_utf8_lossy(&refused.stderr).into_owned();
        assert!(text.contains("could not lock config file"), "{text}");
        assert_eq!(fs::read_to_string(&lock)?, "theirs");
        Ok(())
    }

    #[test]
    fn config_lock_waits_grow_and_end_within_five_seconds() {
        assert_eq!(LOCK_LIMIT, Duration::from_secs(5));
        assert!(LOCK_WAITS.is_sorted_by(|one, next| one < next));
        let whole: Duration = LOCK_WAITS.iter().sum();
        assert!(whole < LOCK_LIMIT && whole > LOCK_LIMIT * 9 / 10);
    }

    #[test]
    fn config_lock_is_the_only_file_that_exists_a_call_waits_for() -> Result<(), Box<dyn Error>> {
        for file in [
            ".git/config",
            "C:/abc/.git/config",
            "/abc d/config.worktree",
        ] {
            let held = printed(
                255,
                &format!("error: could not lock config file {file}: File exists\n"),
            );
            assert!(config_locked(&SET, &held), "{file}");
            assert!(!config_locked(&["worktree", "add"], &held), "{file}");
        }
        for (code, stderr) in [
            (
                255,
                "error: could not lock config file .git/config: No such file or directory\n",
            ),
            (
                128,
                "fatal: Unable to create '.git/index.lock': File exists.\n",
            ),
            (
                255,
                "error: Unable to create '.git/refs/heads/made.lock': File exists.\n",
            ),
            (3, "error: invalid config file .git/config\n"),
            (5, ""),
        ] {
            let runs = Cell::new(0);
            past_a_busy_config(&SET, CALL_LIMIT, || {
                runs.set(runs.get() + 1);
                Ok(printed(code, stderr))
            })?;
            assert_eq!(runs.get(), 1, "{stderr}");
        }
        Ok(())
    }

    /// A second run would say that the branch exists.
    #[test]
    fn config_lock_met_after_a_branch_was_made_is_not_retried() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let lock = locked(dir.path())?;
        fs::remove_file(&lock)?;
        let ran = |args: &[&str]| within(dir.path(), args, CALL_LIMIT, None);
        let settings = ["-c", "user.name=eawf fixture", "-c", "user.email="];
        let commit = ["commit", "--quiet", "--allow-empty", "-m", "one"];
        for args in [
            &[&settings[..], &commit].concat()[..],
            &["config", "branch.autoSetupMerge", "always"],
            &["branch", "base"],
        ] {
            let done = ran(args)?;
            assert!(done.status.success(), "{done:?}");
        }
        fs::write(&lock, "theirs")?;

        let tree = dir.path().join("tree");
        let tree = tree.to_string_lossy();
        let failed = ran(&["worktree", "add", "-b", "made", &tree, "base"])?;

        let text = String::from_utf8_lossy(&failed.stderr).into_owned();
        assert!(!failed.status.success(), "{text}");
        assert!(text.contains("could not lock config file"), "{text}");
        assert!(!text.contains("already exists"), "{text}");
        assert!(ran(&["rev-parse", "--verify", "made"])?.status.success());
        Ok(())
    }

    #[test]
    fn config_lock_words_are_gits_own_in_every_locale() {
        for args in [&SET[..], &["config", "--get", "abc.setting"]] {
            let call = git(Path::new("."), args);
            let locale = call.get_envs().find(|(name, _)| *name == "LC_ALL");
            assert_eq!(locale, Some(("LC_ALL".as_ref(), Some("C".as_ref()))));
        }
    }

    #[test]
    fn a_git_call_on_a_worktree_gets_one_minute() {
        assert_eq!(CALL_LIMIT, Duration::from_secs(60));
    }

    #[cfg(unix)]
    #[test]
    fn a_git_call_that_does_not_end_is_killed_at_its_limit() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        // The read of a configuration that is a FIFO never ends.
        let fifo = dir.path().join("config");
        let made = eawf_layout::process::command("mkfifo")
            .arg(&fifo)
            .stdin(std::process::Stdio::null())
            .status()?;
        assert!(made.success());
        let args = [
            "config".as_ref(),
            "--file".as_ref(),
            fifo.as_os_str(),
            "--list".as_ref(),
        ];

        let refused = within(dir.path(), &args, Duration::from_secs(1), None);

        assert!(
            matches!(
                &refused,
                Err(super::GitError::TimedOut { command, seconds: 1, gone: true }) if command.starts_with("config --file")
            ),
            "{refused:?}"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_git_call_killed_at_its_limit_leaves_no_child() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let pid = dir.path().join("pid");
        let alias = format!(
            "alias.hang=!sleep 600 & echo $! > '{}'; wait",
            pid.display()
        );

        let refused = within(
            dir.path(),
            &["-c", &alias, "hang"],
            Duration::from_secs(2),
            None,
        );

        assert!(
            matches!(refused, Err(GitError::TimedOut { .. })),
            "{refused:?}"
        );
        let pid = std::fs::read_to_string(&pid)?;
        let alive = eawf_layout::process::command("ps")
            .args(["-o", "pid=", "-p", pid.trim()])
            .stdin(std::process::Stdio::null())
            .output()?;
        assert!(alive.stdout.is_empty(), "the child {pid} of git lives on");
        Ok(())
    }

    #[test]
    fn a_bounded_git_call_gives_its_whole_output_and_status() -> Result<(), Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let limit = Duration::from_secs(60);

        let listed = within(dir.path(), &["help", "--all"], limit, None)?;
        assert!(listed.status.success(), "{listed:?}");
        assert!(!listed.stdout.is_empty());
        let failed = within(dir.path(), &["no-such-command"], limit, None)?;
        assert_eq!(failed.status.code(), Some(1), "{failed:?}");
        assert!(!failed.stderr.is_empty());
        Ok(())
    }
}
