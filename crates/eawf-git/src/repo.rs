//! Where a directory sits in git: its common and own git directories, the
//! branch the remote names as its default and the hosts of `origin`; and the
//! commit a branch is at.

use std::path::{MAIN_SEPARATOR_STR, Path, PathBuf};
use std::time::Duration;

use crate::run::{self, GitError};

/// The exit status `git` gives when the directory is in no repository.
const NOT_A_REPOSITORY: i32 = 128;

/// The exit status `git rev-parse --verify --quiet` gives for a name it
/// cannot resolve.
const NOT_RESOLVED: i32 = 1;

/// The exit status `git config --get-all` gives when no file sets the key.
const NO_SUCH_KEY: i32 = 1;

/// The exit status `git remote` gives when the remote does not exist.
const NO_SUCH_REMOTE: i32 = 2;

/// The exit status `git remote get-url` gave for that before git 2.30, as
/// for any other failure.
const NO_SUCH_REMOTE_BEFORE_2_30: i32 = 128;

/// The remote-tracking ref whose target names the remote's default branch.
const ORIGIN_HEAD: &str = "refs/remotes/origin/HEAD";

/// The git directories of the repository a directory lies in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    /// Whether the repository is bare.
    pub bare: bool,
    /// The common git directory, shared by every worktree; absolute.
    pub common_dir: PathBuf,
    /// The git directory of the worktree the directory lies in; absolute.
    pub git_dir: PathBuf,
}

impl Location {
    /// Whether the directory lies in a linked worktree, whose own git
    /// directory sits under the common one.
    #[must_use]
    pub fn linked(&self) -> bool {
        self.common_dir != self.git_dir
    }
}

/// Locates the repository `dir` lies in with one `git rev-parse`.
///
/// Returns `None` when `dir` lies in no repository.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started,
/// [`GitError::TimedOut`] when it does not end, and [`GitError::Failed`]
/// when it fails other than by finding no repository or prints other than
/// its three lines.
pub fn locate(dir: &Path) -> Result<Option<Location>, GitError> {
    let args = [
        "rev-parse",
        "--is-bare-repository",
        "--path-format=absolute",
        "--git-common-dir",
        "--git-dir",
    ];
    let output = run::bounded(dir, &args)?;
    if output.status == Some(NOT_A_REPOSITORY) {
        return Ok(None);
    }
    let lines: Vec<&str> = output.stdout.lines().collect();
    match (output.status, lines.as_slice()) {
        (Some(0), [bare, common_dir, git_dir]) => Ok(Some(Location {
            bare: *bare == "true",
            common_dir: native_path(common_dir),
            git_dir: native_path(git_dir),
        })),
        _ => Err(run::failed(&args, &output)),
    }
}

/// Returns the branch `origin/HEAD` points at, such as `dev`, or `None`
/// when the repository has no such ref, as a repository without a remote
/// or one cloned without its default branch has none.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started.
pub fn origin_default_branch(dir: &Path) -> Result<Option<String>, GitError> {
    let output = run::output(dir, ["symbolic-ref", "--quiet", "--short", ORIGIN_HEAD])?;
    if output.status != Some(0) {
        return Ok(None);
    }
    Ok(output
        .stdout
        .trim()
        .strip_prefix("origin/")
        .filter(|branch| !branch.is_empty())
        .map(str::to_owned))
}

/// Returns the commit the branch `reference`, as `refs/heads/main`, is at in
/// the repository of `dir`; `None` when there is no such branch, as before
/// its first commit. Each git call takes at most `limit`.
///
/// # Errors
///
/// Returns [`GitError::Failed`] with git's reason when the branch is there and
/// its commit cannot be read, [`GitError::TimedOut`] when git does not end and
/// [`GitError::Spawn`] when it cannot be started.
pub fn branch_commit(
    dir: &Path,
    reference: &str,
    limit: Duration,
) -> Result<Option<String>, GitError> {
    let call = |args: &[&str]| run::within(dir, args, limit, None).map(|out| run::decoded(&out));
    let commit = format!("{reference}^{{commit}}");
    let parse = ["rev-parse", "--verify", "--quiet", &commit];
    let parsed = call(&parse)?;
    match parsed.status {
        Some(0) => return Ok(Some(parsed.stdout.trim().to_owned())),
        Some(NOT_RESOLVED) => {}
        _ => return Err(run::failed(&parse, &parsed)),
    }
    // That status is also the one of a branch whose file or commit cannot be
    // read. The list of names has or warns for those and does neither for no
    // branch.
    let list = ["for-each-ref", "--format=%(refname)", reference];
    let mut listed = call(&list)?;
    if listed.status == Some(0) {
        // It also reads the branches whose names begin with this one.
        let warnings = listed.stderr.lines();
        let warnings: Vec<_> = warnings
            .filter(|line| !is_of_another(line, reference))
            .collect();
        listed.stderr = warnings.join("\n");
    }
    if listed.status != Some(0) || !listed.stderr.is_empty() {
        return Err(run::failed(&list, &listed));
    }
    if !listed.stdout.lines().any(|name| name == reference) {
        return Ok(None);
    }
    // The full list reads the commits too and says which one it cannot.
    let list = ["for-each-ref", reference];
    let listed = call(&list)?;
    Err(if listed.status == Some(0) {
        run::failed(&parse, &parsed)
    } else {
        run::failed(&list, &listed)
    })
}

/// Whether the line `warning` of git's error output names a reference and
/// none that it names is `reference`.
fn is_of_another(warning: &str, reference: &str) -> bool {
    let mut names = warning
        .split_whitespace()
        .map(|word| word.trim_matches(|end| matches!(end, '\'' | '"' | ':' | ',')))
        .filter(|word| word.starts_with("refs/"))
        .peekable();
    names.peek().is_some() && names.all(|name| name != reference)
}

/// Returns the host of every URL of `origin`, each once: those it fetches
/// from, then those it pushes to. A URL that `insteadOf` or
/// `pushInsteadOf` rewrites gives both the host the configuration names and
/// the one git connects to. The host is `github.com` for
/// `https://github.com/a/b.git` or for the scp-like
/// `<user>@github.com:a/b.git`, with any port and user left off; an IPv6
/// address keeps its brackets.
///
/// Returns none when the repository has no `origin`, and leaves out a URL
/// that names no remote host: a local path or a `file://` URL.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when it fails other than by finding no `origin`,
/// as on a configuration it cannot read or outside a repository.
pub fn origin_hosts(dir: &Path) -> Result<Vec<String>, GitError> {
    let configured = |key| {
        let args = ["config", "--get-all", key];
        let output = run::output(dir, args)?;
        match output.status {
            Some(0) => Ok(Some(output.stdout)),
            Some(NO_SUCH_KEY) => Ok(None),
            _ => Err(run::failed(&args, &output)),
        }
    };
    let url = configured("remote.origin.url")?;
    let push_url = configured("remote.origin.pushurl")?;
    let has_url = url.is_some() || push_url.is_some();
    // Without a URL git takes the name `origin` for one, which a rewrite
    // still leads to a host. The first call fails where git refuses the
    // repository, so that a failure below can only mean no such remote.
    let named = if has_url {
        String::new()
    } else {
        run::checked(dir, &["rev-parse", "--git-dir"])?;
        run::checked(dir, &["ls-remote", "--get-url", "origin"])?
    };
    let effective = |args: &[&str]| {
        let output = run::output(dir, args)?;
        match output.status {
            Some(0) => Ok(output.stdout),
            Some(NO_SUCH_REMOTE | NO_SUCH_REMOTE_BEFORE_2_30) if !has_url => Ok(String::new()),
            _ => Err(run::failed(args, &output)),
        }
    };
    let urls = [
        url.unwrap_or_default(),
        effective(&["remote", "get-url", "--all", "origin"])?,
        push_url.unwrap_or_default(),
        effective(&["remote", "get-url", "--push", "--all", "origin"])?,
        named,
    ];
    let mut hosts: Vec<String> = Vec::new();
    for host in urls
        .iter()
        .flat_map(|urls| urls.lines())
        .filter_map(url_host)
    {
        if !hosts.iter().any(|known| known == host) {
            hosts.push(host.to_owned());
        }
    }
    Ok(hosts)
}

/// Returns the host of a git remote URL in git's own reading: a URL with
/// a scheme names its host after `//`, and a text with a `:` before any
/// `/` is the scp-like `[<user>@]<host>:<path>`; anything else, and a
/// `file` URL, is a local path.
fn url_host(url: &str) -> Option<&str> {
    let authority = match url.split_once("://") {
        Some((scheme, rest)) => {
            if scheme.eq_ignore_ascii_case("file") {
                return None;
            }
            rest.split('/').next().unwrap_or_default()
        }
        None => {
            let before = url.get(..scp_colon(url)?)?;
            if before.contains('/') || is_drive(before) {
                return None;
            }
            before
        }
    };
    let host = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = match host.find(']') {
        Some(end) if host.starts_with('[') => &host[..=end],
        _ => host.split(':').next().unwrap_or_default(),
    };
    (!host.is_empty()).then_some(host)
}

/// Returns where the first `:` outside brackets is, the one that ends the
/// host of an scp-like address; an IPv6 host in brackets holds colons of
/// its own.
fn scp_colon(url: &str) -> Option<usize> {
    let mut bracketed = false;
    for (index, char) in url.char_indices() {
        match char {
            '[' => bracketed = true,
            ']' => bracketed = false,
            ':' if !bracketed => return Some(index),
            _ => {}
        }
    }
    None
}

/// Whether `text` is a drive letter, as `C` of `C:/repo`, which git reads
/// as a local path on Windows.
fn is_drive(text: &str) -> bool {
    text.len() == 1 && text.bytes().all(|byte| byte.is_ascii_alphabetic())
}

/// Rebuilds a path git printed with the platform separator: Git for
/// Windows prints `C:/repo`.
fn native_path(text: &str) -> PathBuf {
    PathBuf::from(text.replace('/', MAIN_SEPARATOR_STR))
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use super::{GitError, branch_commit, origin_hosts};
    use crate::run::{self, CALL_LIMIT};

    type TestResult = Result<(), Box<dyn Error>>;

    fn git(dir: &Path, args: &[&str]) -> TestResult {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()?;
        if !status.success() {
            return Err(format!("git {} failed", args.join(" ")).into());
        }
        Ok(())
    }

    #[test]
    fn branch_commit_tells_a_missing_branch_from_one_git_cannot_read() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        let read = |name: &str| branch_commit(dir, &format!("refs/heads/{name}"), CALL_LIMIT);
        assert!(read("main").is_err(), "no repository");
        git(dir, &["init", "--quiet", "--initial-branch=main"])?;
        assert_eq!(read("main")?, None, "no commit yet");
        git(dir, &["config", "user.name", "eawf fixture"])?;
        git(dir, &["config", "user.email", ""])?;
        git(dir, &["commit", "--quiet", "--allow-empty", "-m", "one"])?;
        let commit = run::checked(dir, &["rev-parse", "HEAD"])?;
        assert_eq!(read("main")?.as_deref(), Some(commit.trim()));
        git(dir, &["branch", "folder/inner"])?;
        assert_eq!(read("folder")?, None, "a folder of branches is none");

        std::fs::write(dir.join("file"), "text")?;
        let blob = run::checked(dir, &["hash-object", "-w", "file"])?;
        let lost = "1234567890".repeat(4);
        for (name, holds, reason) in [
            ("lost", lost.as_str(), lost.as_str()),
            ("junk", "junk", "refs/heads/junk"),
            ("blob", blob.trim(), "blob"),
        ] {
            std::fs::write(dir.join(".git/refs/heads").join(name), format!("{holds}\n"))?;
            let refused = read(name);
            assert!(
                matches!(&refused, Err(GitError::Failed { stderr, .. })
                    if stderr.contains(reason)),
                "{name}: {refused:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn branch_commit_ignores_the_branches_beside_a_missing_one() -> TestResult {
        let lost = "1234567890".repeat(4);
        for beside in ["main/inner", "main-other"] {
            for holds in ["junk", lost.as_str()] {
                let root = tempfile::tempdir()?;
                let dir = root.path();
                git(dir, &["init", "--quiet", "--initial-branch=other"])?;
                let file = dir.join(".git/refs/heads").join(beside);
                std::fs::create_dir_all(file.parent().ok_or("no folder")?)?;
                std::fs::write(file, format!("{holds}\n"))?;
                let found = branch_commit(dir, "refs/heads/main", CALL_LIMIT)
                    .map_err(|error| format!("{beside} {holds}: {error}"))?;
                assert_eq!(found, None, "{beside} {holds}");
                let read = branch_commit(dir, &format!("refs/heads/{beside}"), CALL_LIMIT);
                assert!(read.is_err(), "{beside} {holds}: {read:?}");
            }
        }
        Ok(())
    }

    #[test]
    fn origin_hosts_reads_url_forms_and_none_without_a_remote_host() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        git(dir, &["init", "--quiet"])?;
        assert!(origin_hosts(dir)?.is_empty(), "no origin");

        let local = dir.join("upstream").display().to_string();
        // The user part is joined at run time, so no literal reads as an
        // address.
        let user = "git";
        let cases = [
            ("https://git.example/a.git".to_owned(), Some("git.example")),
            (
                "HTTPS://Git.Example:8443/a.git".to_owned(),
                Some("Git.Example"),
            ),
            (
                format!("ssh://{user}@git.example:2222/a.git"),
                Some("git.example"),
            ),
            (format!("{user}@git.example:a/b.git"), Some("git.example")),
            ("git.example:a/b.git".to_owned(), Some("git.example")),
            (format!("ssh://{user}@[::1]:22/a.git"), Some("[::1]")),
            (format!("{user}@[::1]:a.git"), Some("[::1]")),
            (format!("file://{local}"), None),
            (local.clone(), None),
            ("../upstream".to_owned(), None),
            ("./a:b".to_owned(), None),
            ("C:/upstream".to_owned(), None),
        ];
        git(dir, &["remote", "add", "origin", "placeholder"])?;
        for (url, host) in cases {
            git(dir, &["remote", "set-url", "origin", &url])?;
            assert_eq!(origin_hosts(dir)?, Vec::from_iter(host), "{url}");
        }
        Ok(())
    }

    #[test]
    fn origin_hosts_reads_every_fetch_and_push_url_of_origin_once() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        git(dir, &["init", "--quiet"])?;
        git(dir, &["remote", "add", "origin", "https://a.example/r.git"])?;
        git(dir, &["remote", "add", "upstream", "https://up.example/r"])?;
        assert_eq!(origin_hosts(dir)?, ["a.example"]);

        let add = |key: &str, url: &str| git(dir, &["config", "--add", key, url]);
        add("remote.origin.pushurl", "https://b.example/r.git")?;
        assert_eq!(origin_hosts(dir)?, ["a.example", "b.example"]);
        add("remote.origin.pushurl", "../local")?;
        add("remote.origin.pushurl", "ssh://a.example/r.git")?;
        add("remote.origin.pushurl", "https://c.example/r.git")?;
        add("remote.origin.url", "https://d.example/r.git")?;
        assert_eq!(
            origin_hosts(dir)?,
            ["a.example", "d.example", "b.example", "c.example"]
        );
        Ok(())
    }

    /// git warns of a file it cannot open, as a folder in its place, and
    /// answers from the others.
    #[test]
    fn origin_hosts_fails_when_a_configuration_file_cannot_be_read() -> TestResult {
        for lost in ["config", "config.worktree"] {
            let root = tempfile::tempdir()?;
            let dir = root.path();
            git(dir, &["init", "--quiet"])?;
            git(dir, &["remote", "add", "origin", "https://a.example/r"])?;
            git(dir, &["config", "extensions.worktreeConfig", "true"])?;
            let file = dir.join(".git").join(lost);
            if file.exists() {
                std::fs::remove_file(&file)?;
            }
            std::fs::create_dir(&file)?;

            let read = origin_hosts(dir);

            // The first read of the configuration already fails.
            assert!(
                matches!(&read, Err(GitError::Failed { command, stderr, .. })
                    if command.ends_with("remote.origin.url") && stderr.contains(lost)),
                "{lost}: {read:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn origin_hosts_fails_with_gits_text_when_git_does() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        git(dir, &["init", "--quiet"])?;
        git(dir, &["remote", "add", "origin", "https://a.example/r.git"])?;
        let config = dir.join(".git").join("config");
        let sound = std::fs::read_to_string(&config)?;
        for broken in ["[broken", "[remote \"origin\"]\n\tpushurl\n"] {
            std::fs::write(&config, format!("{sound}{broken}"))?;
            let read = origin_hosts(dir);
            let Err(GitError::Failed { status, stderr, .. }) = &read else {
                return Err(format!("{broken:?} gave {read:?}").into());
            };
            assert_eq!(status, "128", "{broken:?}");
            assert!(stderr.contains("config"), "{stderr}");
        }
        assert!(origin_hosts(&dir.join("absent")).is_err());
        Ok(())
    }

    #[test]
    fn origin_hosts_reads_the_configured_and_the_rewritten_host() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        git(dir, &["init", "--quiet"])?;
        git(dir, &["remote", "add", "origin", "https://a.example/r.git"])?;
        let set = |key: &str, url: &str| git(dir, &["config", key, url]);
        set("url.https://fetch.example/.insteadOf", "https://a.example/")?;
        set(
            "url.https://push.example/.pushInsteadOf",
            "https://a.example/",
        )?;
        assert_eq!(
            origin_hosts(dir)?,
            ["a.example", "fetch.example", "push.example"]
        );

        set("remote.origin.pushurl", "https://b.example/r.git")?;
        set("url.https://c.example/.insteadOf", "https://b.example/")?;
        assert_eq!(
            origin_hosts(dir)?,
            ["a.example", "fetch.example", "b.example", "c.example"]
        );
        Ok(())
    }

    #[test]
    fn origin_hosts_of_an_origin_without_a_url_are_those_git_still_reaches() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        assert!(origin_hosts(dir).is_err(), "no repository");
        git(dir, &["init", "--quiet"])?;
        let set = |key: &str, value: &str| git(dir, &["config", key, value]);

        // git then takes the name `origin` for a local path.
        set("remote.origin.prune", "true")?;
        assert!(origin_hosts(dir)?.is_empty(), "a section without a URL");
        set("remote.origin.pushurl", "https://push.example/r.git")?;
        assert_eq!(origin_hosts(dir)?, ["push.example"]);
        git(dir, &["config", "--remove-section", "remote.origin"])?;

        // A rewrite can match the name itself.
        set("url.https://name.example/.insteadOf", "origin")?;
        assert_eq!(origin_hosts(dir)?, ["name.example"], "no section");
        set("remote.origin.prune", "true")?;
        assert_eq!(origin_hosts(dir)?, ["name.example"], "a section");
        git(dir, &["config", "--remove-section", "remote.origin"])?;
        git(
            dir,
            &["config", "--remove-section", "url.https://name.example/"],
        )?;

        // The remote files that came before the configuration.
        let remotes = dir.join(".git").join("remotes");
        std::fs::create_dir_all(&remotes)?;
        std::fs::write(
            remotes.join("origin"),
            "URL: https://a.example/r\nURL: https://b.example/r\n",
        )?;
        assert_eq!(origin_hosts(dir)?, ["a.example", "b.example"]);
        Ok(())
    }

    /// Names the repository to the copy of a test that runs with a stub git
    /// on its `PATH`.
    #[cfg(unix)]
    const OLD_GIT_REPO: &str = "EAWF_TEST_OLD_GIT_REPO";

    /// Runs again in a process whose git exits 128 when it is asked for the
    /// URL of a missing remote, as git before 2.30 does.
    #[cfg(unix)]
    #[test]
    fn origin_hosts_reads_no_origin_from_a_git_before_2_30() -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        if let Some(dir) = std::env::var_os(OLD_GIT_REPO) {
            let dir = Path::new(&dir);
            assert!(origin_hosts(dir)?.is_empty(), "no origin");
            // With a URL set the same status is a failure.
            git(dir, &["config", "remote.origin.url", "https://a.example/r"])?;
            assert!(origin_hosts(dir).is_err(), "an origin git cannot read");
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo)?;
        git(&repo, &["init", "--quiet"])?;
        let path = std::env::var_os("PATH").ok_or("no PATH")?;
        let real = std::env::split_paths(&path)
            .map(|folder| folder.join("git"))
            .find(|git| git.is_file())
            .ok_or("no git on PATH")?;
        let stub = root.path().join("git");
        let script = format!(
            "#!/bin/sh\ncase \"$*\" in *'remote get-url'*)\n  echo \"fatal: No such remote 'origin'\" >&2\n  exit 128 ;;\nesac\nexec '{}' \"$@\"\n",
            real.display()
        );
        std::fs::write(&stub, script)?;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755))?;
        let folders =
            std::iter::once(root.path().to_path_buf()).chain(std::env::split_paths(&path));
        let output = Command::new(std::env::current_exe()?)
            .args([
                "repo::tests::origin_hosts_reads_no_origin_from_a_git_before_2_30",
                "--exact",
                "--nocapture",
            ])
            .env("PATH", std::env::join_paths(folders)?)
            .env(OLD_GIT_REPO, &repo)
            .stdin(Stdio::null())
            .output()?;
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && text.contains("1 passed"),
            "{text}{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}
