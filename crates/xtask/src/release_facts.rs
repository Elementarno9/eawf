//! `cargo xtask release-facts`: computes the release preflight facts of one commit.
//!
//! The release workflow's `prepare` job runs it on the gated commit L before
//! it drafts a release. It first decides whether there is anything to
//! release at all, then runs preflight checks P1 to P8 and P10 on the tree
//! of L, with `.ea/config.toml` read from that tree.

use std::fmt;
use std::path::Path;
use std::process::ExitCode;

use eawf_release::facts::{Facts, FactsError, GitHubNpm};
use eawf_release::preflight::{self, CheckResult, GitError, PreflightError, Subject, Tree};
use eawf_release::repo_config::{RepoConfig, RepoConfigError, Target};
use serde::Serialize;

/// Arguments of `cargo xtask release-facts`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The commit to check, L: any revision that names a commit.
    #[arg(long)]
    pub sha: String,
    /// Print the result as one JSON object instead of one line per check.
    #[arg(long)]
    pub json: bool,
}

/// Runs `cargo xtask release-facts` in the repository of the current
/// directory, asking `gh` and `npm` for the remote facts.
///
/// Without `--json` each check prints one line, `P<n> passed`, `P<n>
/// failed: <reason>` or `P<n> skipped: <reason>`, or a single `nothing to
/// release: <why>` line. With `--json` standard output holds only the JSON
/// object and each failed check's line goes to standard error.
///
/// # Returns
///
/// Exit status 0 when every check passed or there is nothing to release, 1
/// when a check failed, 2 on a usage error (a revision that names no commit,
/// an invalid `.ea/config.toml`), and 3 when git, `gh` or `npm` cannot run
/// or fails.
pub fn run(args: Args) -> ExitCode {
    let repo = Path::new(".");
    match report(repo, &args.sha, &GitHubNpm::new(repo)) {
        Ok(report) => {
            if args.json {
                match serde_json::to_string_pretty(&report) {
                    Ok(text) => println!("{text}"),
                    Err(error) => {
                        eprintln!("release-facts: {error}");
                        return ExitCode::from(3);
                    }
                }
                for check in report
                    .checks
                    .iter()
                    .filter(|check| check.outcome == "failed")
                {
                    eprintln!("{}", check.line);
                }
            } else if let Some(reason) = &report.reason
                && report.checks.is_empty()
            {
                println!("{reason}");
            } else {
                for check in &report.checks {
                    println!("{}", check.line);
                }
            }
            ExitCode::from(report.exit_code)
        }
        Err(error) => {
            eprintln!("release-facts: {error}");
            ExitCode::from(error.exit_code())
        }
    }
}

/// The result of `release-facts` for one commit, as `--json` prints it.
#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    /// Whether a release of L may be drafted: there is something to release
    /// and every check passed.
    pub release: bool,
    /// The workspace version at L, or `None` when it does not parse.
    pub version: Option<String>,
    /// The channel of that version, `prerelease` or `stable`.
    pub channel: Option<String>,
    /// Why there is no release: `nothing to release: <why>` or `preflight
    /// failed: <checks>`; `None` when `release` is true.
    pub reason: Option<String>,
    /// Each check with its outcome; empty when there is nothing to release.
    pub checks: Vec<CheckLine>,
    /// The exit status the result maps to.
    #[serde(skip)]
    pub exit_code: u8,
}

/// One check of the report.
#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
pub struct CheckLine {
    /// The check, `P1` to `P10`.
    pub check: String,
    /// `passed`, `failed` or `skipped`.
    pub outcome: &'static str,
    /// The reason of a failed or skipped check.
    pub reason: Option<String>,
    /// The check's line as printed.
    #[serde(skip)]
    pub line: String,
}

impl From<&CheckResult> for CheckLine {
    fn from(result: &CheckResult) -> Self {
        Self {
            check: result.id.to_string(),
            outcome: result.outcome.name(),
            reason: result.outcome.reason().map(str::to_owned),
            line: result.to_string(),
        }
    }
}

/// Computes the report for revision `rev` of the repository at `repo`.
///
/// There is nothing to release when `release.targets` is empty or only
/// `tag`, or when a tag or a GitHub Release `v<version>` already exists;
/// otherwise the preflight runs.
///
/// # Errors
///
/// [`Error`] when `rev` names no commit, `.ea/config.toml` at L is invalid,
/// or git or `facts` cannot answer.
pub fn report(repo: &Path, rev: &str, facts: &dyn Facts) -> Result<Report, Error> {
    let sha = preflight::resolve_commit(repo, rev)?.ok_or_else(|| Error::NotACommit {
        rev: rev.to_owned(),
    })?;
    let tree = Tree::extract(repo, &sha)?;
    let config = RepoConfig::read(tree.path())?;
    let version = preflight::workspace_version(tree.path());
    let nothing = |why: String| Report {
        release: false,
        version: version.as_ref().ok().map(ToString::to_string),
        channel: version.as_ref().ok().map(|v| v.channel().to_string()),
        reason: Some(format!("nothing to release: {why}")),
        checks: Vec::new(),
        exit_code: 0,
    };
    if config.targets.is_empty() {
        return Ok(nothing("release.targets is empty".to_owned()));
    }
    if config.targets == [Target::Tag] {
        return Ok(nothing(
            "release.targets is [tag], which the repository's own workflow releases".to_owned(),
        ));
    }
    if let Ok(version) = &version {
        let tag = format!("v{version}");
        if preflight::tag_commit(repo, &tag)?.is_some() {
            return Ok(nothing(format!("tag {tag} exists")));
        }
        if facts.releases()?.iter().any(|release| release.tag == tag) {
            return Ok(nothing(format!("release {tag} exists")));
        }
    }
    let subject = Subject {
        repo,
        sha: &sha,
        tree: tree.path(),
        config: &config,
        version: &version,
    };
    let results = preflight::run(&subject, facts)?;
    let exit_code = preflight::exit_code(&results);
    let checks: Vec<CheckLine> = results.iter().map(CheckLine::from).collect();
    let failed: Vec<&str> = checks
        .iter()
        .filter(|check| check.outcome == "failed")
        .map(|check| check.check.as_str())
        .collect();
    Ok(Report {
        release: failed.is_empty(),
        version: version.as_ref().ok().map(ToString::to_string),
        channel: version.as_ref().ok().map(|v| v.channel().to_string()),
        reason: (!failed.is_empty()).then(|| format!("preflight failed: {}", failed.join(", "))),
        checks,
        exit_code,
    })
}

/// Why `release-facts` produced no report.
#[derive(Debug)]
pub enum Error {
    /// The revision names no commit.
    NotACommit {
        /// The revision as given.
        rev: String,
    },
    /// `.ea/config.toml` at L cannot drive the release flow.
    Config(RepoConfigError),
    /// git failed.
    Git(GitError),
    /// The remote facts source failed.
    Facts(FactsError),
}

impl Error {
    /// The exit status: 2 for a usage or configuration error, 3 when a
    /// program failed.
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::NotACommit { .. } | Self::Config(_) => 2,
            Self::Git(_) | Self::Facts(_) => 3,
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotACommit { rev } => write!(f, "{rev} is not a commit"),
            Self::Config(error) => error.fmt(f),
            Self::Git(error) => error.fmt(f),
            Self::Facts(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {}

impl From<RepoConfigError> for Error {
    fn from(error: RepoConfigError) -> Self {
        Self::Config(error)
    }
}

impl From<GitError> for Error {
    fn from(error: GitError) -> Self {
        Self::Git(error)
    }
}

impl From<FactsError> for Error {
    fn from(error: FactsError) -> Self {
        Self::Facts(error)
    }
}

impl From<PreflightError> for Error {
    fn from(error: PreflightError) -> Self {
        match error {
            PreflightError::Git(error) => Self::Git(error),
            PreflightError::Facts(error) => Self::Facts(error),
        }
    }
}
