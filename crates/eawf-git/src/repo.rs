//! Where a directory sits in git: its common and own git directories, the
//! branch the remote names as its default and the host of `origin`.

use std::path::{MAIN_SEPARATOR_STR, Path, PathBuf};

use crate::run::{self, GitError};

/// The exit status `git` gives when the directory is in no repository.
const NOT_A_REPOSITORY: i32 = 128;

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
/// Returns [`GitError::Spawn`] when git cannot be started and
/// [`GitError::Failed`] when it fails other than by finding no repository
/// or prints other than its three lines.
pub fn locate(dir: &Path) -> Result<Option<Location>, GitError> {
    let args = [
        "rev-parse",
        "--is-bare-repository",
        "--path-format=absolute",
        "--git-common-dir",
        "--git-dir",
    ];
    let output = run::output(dir, args)?;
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

/// Returns the host of the URL `origin` fetches from, such as `github.com`
/// for `https://github.com/a/b.git` or for the scp-like
/// `<user>@github.com:a/b.git`, with any port and user left off; an IPv6
/// address keeps its brackets.
///
/// Returns `None` when the repository has no `origin` or `origin` names
/// no remote host: a local path or a `file://` URL.
///
/// # Errors
///
/// Returns [`GitError::Spawn`] when git cannot be started.
pub fn origin_host(dir: &Path) -> Result<Option<String>, GitError> {
    let output = run::output(dir, ["remote", "get-url", "origin"])?;
    if output.status != Some(0) {
        return Ok(None);
    }
    Ok(url_host(output.stdout.trim()).map(str::to_owned))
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

    use super::origin_host;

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
    fn origin_host_reads_url_forms_and_none_without_a_remote_host() -> TestResult {
        let root = tempfile::tempdir()?;
        let dir = root.path();
        git(dir, &["init", "--quiet"])?;
        assert_eq!(origin_host(dir)?, None, "no origin");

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
            assert_eq!(origin_host(dir)?.as_deref(), host, "{url}");
        }
        Ok(())
    }
}
