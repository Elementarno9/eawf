//! The release preflight: checks P1 to P8 and P10 on one landed commit L.
//!
//! Every check is computed from L, the repository's history and public
//! remote facts, so the result on a pull request head equals the result
//! after that head landed unchanged. A check that fails names its reason; a
//! source that cannot be asked is a [`PreflightError`], never a failed check,
//! so an outage is not mistaken for a verdict on the release.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::facts::{Attestation, CheckRun, Facts, FactsError, GateManifest, Release};
use crate::manifest::ReleaseManifest;
use crate::p10;
use crate::platform::PLATFORMS;
use crate::repo_config::{RepoConfig, Target};
use crate::version::{Channel, ReleaseVersion, VersionError};

/// The check run of `gate.yaml` that aggregates the gate jobs.
const GATE_SUITE: &str = "gate-suite";

/// The npm package whose published integrity P8 compares.
const MAIN_PACKAGE: &str = "@elementarno/eawf";

/// The paths of the eawf 0.7.4 state, which this repository never commits
/// before its state is imported.
const LEGACY_STATE_PATHS: [&str; 7] = [
    "AGENTS.md",
    ".ea/config.yaml",
    ".ea/epoch2-opt-in.json",
    ".ea/generations/",
    ".ea/store/",
    ".ea/indexes/",
    ".ea/state.json",
];

/// The folder of the seal files.
const SEAL_DIR: &str = ".ea/state/";

/// The folder of the eawf 0.7.4 generations.
const GENERATIONS_DIR: &str = ".ea/generations/";

/// One preflight check, numbered as the release design numbers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckId {
    /// The workspace version is above every released version of its line.
    P1,
    /// `CHANGELOG.md` has a non-empty section for the version.
    P2,
    /// The seal: one commit of the pull request range touches `.ea/`.
    P3,
    /// The landed commits are on the integration branch.
    P4,
    /// A successful `gate-suite` check run exists on the gated commit.
    P5,
    /// The gate's manifest exists, is attested and lists every platform.
    P6,
    /// No tag `v<version>` exists, or it points at L.
    P7,
    /// npm serves the version with the manifest's integrity, or not at all.
    P8,
    /// The six documents an outside user reads hold at L.
    P10,
}

impl fmt::Display for CheckId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

/// The outcome of one check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The check holds.
    Passed,
    /// The check does not hold; the text says why.
    Failed(String),
    /// The check does not apply; the text says why.
    Skipped(String),
}

impl Outcome {
    /// The outcome's name: `passed`, `failed` or `skipped`.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Passed => "passed",
            Self::Failed(_) => "failed",
            Self::Skipped(_) => "skipped",
        }
    }

    /// The reason of a failed or skipped check; `None` for a passed one.
    #[must_use]
    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Passed => None,
            Self::Failed(reason) | Self::Skipped(reason) => Some(reason),
        }
    }
}

/// One check with its outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    /// The check.
    pub id: CheckId,
    /// Its outcome.
    pub outcome: Outcome,
}

impl fmt::Display for CheckResult {
    /// Writes `P<n> passed`, `P<n> failed: <reason>` or `P<n> skipped:
    /// <reason>`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.outcome.reason() {
            None => write!(f, "{} {}", self.id, self.outcome.name()),
            Some(reason) => write!(f, "{} {}: {reason}", self.id, self.outcome.name()),
        }
    }
}

/// The exit status a preflight result maps to: 1 when any check failed,
/// else 0.
#[must_use]
pub fn exit_code(checks: &[CheckResult]) -> u8 {
    u8::from(
        checks
            .iter()
            .any(|check| matches!(check.outcome, Outcome::Failed(_))),
    )
}

/// The commit under check and what is known about it locally.
#[derive(Debug, Clone, Copy)]
pub struct Subject<'a> {
    /// A folder of the repository, where git runs.
    pub repo: &'a Path,
    /// L, the full object id of the commit.
    pub sha: &'a str,
    /// The tree of L, extracted by [`Tree::extract`].
    pub tree: &'a Path,
    /// The release leaves of `.ea/config.toml` at L.
    pub config: &'a RepoConfig,
    /// The workspace version at L, as [`workspace_version`] read it.
    pub version: &'a Result<ReleaseVersion, WorkspaceVersionError>,
}

/// Runs checks P1 to P8 and P10 on `subject`, in that order, asking `facts`
/// for the remote facts.
///
/// P5 and P6 apply to the targets `github` and `npm`, P8 to `npm`, P10 to
/// `github` and `npm`; a check that does not apply is skipped. Without a
/// valid workspace version P1 fails and the checks that need the version are
/// skipped.
///
/// # Returns
///
/// One [`CheckResult`] per check.
///
/// # Errors
///
/// [`PreflightError`] when git or the facts source cannot be asked.
pub fn run(subject: &Subject<'_>, facts: &dyn Facts) -> Result<Vec<CheckResult>, PreflightError> {
    let targets = &subject.config.targets;
    let hosted = targets.contains(&Target::Github) || targets.contains(&Target::Npm);
    let version = subject.version.as_ref().ok();
    let no_version = || Outcome::Skipped("no valid workspace version".to_owned());
    let not_hosted = || Outcome::Skipped("release.targets has neither github nor npm".to_owned());

    let p1 = match subject.version {
        Err(error) => Outcome::Failed(error.to_string()),
        Ok(version) => p1(version, &facts.releases()?),
    };
    let p2 = version.map_or_else(no_version, |version| p2(subject.tree, version));
    let seal = SealMode::of(subject.tree);
    let p3 = p3(subject, seal)?;
    let p4 = p4(subject, seal, version)?;
    let (p5, p6, manifest) = if hosted {
        let manifest = checked_manifest(facts.gate_manifest(subject.sha)?, subject.sha);
        (
            p5(subject.sha, &facts.check_runs(subject.sha)?),
            p6(&manifest),
            Some(manifest),
        )
    } else {
        (not_hosted(), not_hosted(), None)
    };
    let p7 = match version {
        None => no_version(),
        Some(version) => p7(subject, version)?,
    };
    let p8 = match (version, manifest) {
        (None, _) => no_version(),
        (Some(_), _) if !targets.contains(&Target::Npm) => {
            Outcome::Skipped("release.targets has no npm".to_owned())
        }
        (Some(version), manifest) => p8(
            version,
            facts.npm_integrity(MAIN_PACKAGE, version)?,
            manifest.as_ref(),
        ),
    };
    let p10 = match version {
        None => no_version(),
        Some(_) if !hosted => not_hosted(),
        Some(version) => match p10::check(subject.tree, version) {
            Ok(()) => Outcome::Passed,
            Err(error) => Outcome::Failed(error.to_string()),
        },
    };

    Ok([
        (CheckId::P1, p1),
        (CheckId::P2, p2),
        (CheckId::P3, p3),
        (CheckId::P4, p4),
        (CheckId::P5, p5),
        (CheckId::P6, p6),
        (CheckId::P7, p7),
        (CheckId::P8, p8),
        (CheckId::P10, p10),
    ]
    .into_iter()
    .map(|(id, outcome)| CheckResult { id, outcome })
    .collect())
}

fn p1(version: &ReleaseVersion, releases: &[Release]) -> Outcome {
    // ReleaseVersion exposes no ordering, so the comparison runs on the
    // SemVer value of the same text.
    let current = match semver::Version::parse(&version.to_string()) {
        Ok(current) => current,
        Err(error) => return Outcome::Failed(format!("version_invalid: {version}: {error}")),
    };
    let blocking = releases
        .iter()
        .filter(|release| !release.draft)
        .filter_map(|release| {
            let released = semver::Version::parse(release.tag.strip_prefix('v')?).ok()?;
            let same_line = released.major == current.major && released.minor == current.minor;
            (same_line && released >= current).then_some((released, &release.tag))
        })
        .max_by(|a, b| a.0.cmp(&b.0));
    match blocking {
        None => Outcome::Passed,
        Some((_, tag)) => Outcome::Failed(format!(
            "version {version} is not greater than the released {tag}"
        )),
    }
}

fn p2(tree: &Path, version: &ReleaseVersion) -> Outcome {
    let text = match std::fs::read_to_string(tree.join("CHANGELOG.md")) {
        Ok(text) => text,
        Err(error) => return Outcome::Failed(format!("CHANGELOG.md cannot be read: {error}")),
    };
    match changelog_section(&text, version) {
        None => Outcome::Failed(format!("CHANGELOG.md has no ## [{version}] section")),
        Some(body) if body.trim().is_empty() => Outcome::Failed(format!(
            "the ## [{version}] section of CHANGELOG.md is empty"
        )),
        Some(_) => Outcome::Passed,
    }
}

/// The body of the `## [<version>]` section of a changelog: the text after
/// the heading line up to the next `## ` heading or the end.
///
/// The heading is `## [<version>]`, optionally followed by a space and more
/// text such as a date.
///
/// # Returns
///
/// The body verbatim, or `None` when the changelog has no such heading.
#[must_use]
pub fn changelog_section<'t>(text: &'t str, version: &ReleaseVersion) -> Option<&'t str> {
    let heading = format!("## [{version}]");
    let mut start = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let bare = line.trim_end_matches(['\n', '\r']);
        match start {
            None => {
                if bare
                    .strip_prefix(heading.as_str())
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
                {
                    start = Some(offset + line.len());
                }
            }
            Some(body) => {
                if bare.starts_with("## ") {
                    return text.get(body..offset);
                }
            }
        }
        offset += line.len();
    }
    start.and_then(|body| text.get(body..))
}

/// What the tree at L holds of the project state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SealMode {
    /// `.ea/state/` exists: the seal rules apply in full.
    Sealed,
    /// No `.ea/state/`, but the eawf 0.7.4 generations are committed.
    LegacyCommitted,
    /// Neither: the repository is still managed by eawf 0.7.4, whose state
    /// is never committed, so no seal commit exists.
    Unsealed,
}

impl SealMode {
    fn of(tree: &Path) -> Self {
        if tree.join(SEAL_DIR).is_dir() {
            Self::Sealed
        } else if tree.join(GENERATIONS_DIR).exists() {
            Self::LegacyCommitted
        } else {
            Self::Unsealed
        }
    }
}

fn p3(subject: &Subject<'_>, seal: SealMode) -> Result<Outcome, GitError> {
    let range = PrRange::of(subject.repo, subject.sha)?;
    match seal {
        SealMode::LegacyCommitted => Ok(Outcome::Failed(format!(
            "no seal file under {SEAL_DIR} at {}, and the tree holds {GENERATIONS_DIR} of eawf 0.7.4",
            subject.sha
        ))),
        SealMode::Unsealed => {
            let touching = range.commits_touching(subject.repo, &LEGACY_STATE_PATHS)?;
            let Some(first) = touching.first() else {
                return Ok(Outcome::Passed);
            };
            let subject_line = commit_subject(subject.repo, first)?;
            let paths = touched_paths(subject.repo, first, &LEGACY_STATE_PATHS)?;
            Ok(Outcome::Failed(format!(
                "commit {first} ({subject_line}) of {range} touches eawf 0.7.4 state: {}",
                paths.join(", ")
            )))
        }
        SealMode::Sealed => {
            let touching = range.commits_touching(subject.repo, &[".ea/"])?;
            if touching.len() == 1 {
                return Ok(Outcome::Passed);
            }
            Ok(Outcome::Failed(format!(
                "{} commits of {range} touch .ea/, expected exactly one, the seal commit{}",
                touching.len(),
                if touching.is_empty() {
                    String::new()
                } else {
                    format!(": {}", touching.join(", "))
                }
            )))
        }
    }
}

fn p4(
    subject: &Subject<'_>,
    seal: SealMode,
    version: Option<&ReleaseVersion>,
) -> Result<Outcome, GitError> {
    let integration = format!("origin/{}", subject.config.integration_branch);
    let Some(tip) = resolve_commit(subject.repo, &integration)? else {
        return Ok(Outcome::Failed(format!(
            "{integration} is not a known ref; fetch it first"
        )));
    };
    // Before the state import no seal commit exists, so the pull request
    // head, which a push landing makes L, stands in for the seal commit A.
    let anchor = match seal {
        SealMode::Sealed => git_stdout(
            subject.repo,
            &["rev-list", "-1", subject.sha, "--", SEAL_DIR],
        )?
        .trim()
        .to_owned(),
        SealMode::LegacyCommitted | SealMode::Unsealed => subject.sha.to_owned(),
    };
    if !is_ancestor(subject.repo, &anchor, &tip)? {
        return Ok(Outcome::Failed(format!(
            "A {anchor} is not reachable from {integration}"
        )));
    }
    if !is_ancestor(subject.repo, subject.sha, &tip)? {
        return Ok(Outcome::Failed(format!(
            "L {} is not on {integration}",
            subject.sha
        )));
    }
    let release_branch = subject
        .config
        .release_branch
        .as_ref()
        .filter(|branch| **branch != subject.config.integration_branch);
    if let (Some(Channel::Stable), Some(branch)) =
        (version.map(ReleaseVersion::channel), release_branch)
    {
        let release = format!("origin/{branch}");
        let Some(release_tip) = resolve_commit(subject.repo, &release)? else {
            return Ok(Outcome::Failed(format!(
                "{release} is not a known ref; fetch it first"
            )));
        };
        if !is_ancestor(subject.repo, &release_tip, subject.sha)? {
            return Ok(Outcome::Failed(format!(
                "{release} is not an ancestor of L {}",
                subject.sha
            )));
        }
    }
    Ok(Outcome::Passed)
}

fn p5(sha: &str, runs: &[CheckRun]) -> Outcome {
    // Only the gate's own check counts; nightly runs carry other names, so a
    // later red night on the same commit changes nothing.
    let suite: Vec<&CheckRun> = runs.iter().filter(|run| run.name == GATE_SUITE).collect();
    if suite
        .iter()
        .any(|run| run.conclusion.as_deref() == Some("success"))
    {
        return Outcome::Passed;
    }
    let seen: Vec<&str> = suite
        .iter()
        .map(|run| run.conclusion.as_deref().unwrap_or("pending"))
        .collect();
    Outcome::Failed(if seen.is_empty() {
        format!("no {GATE_SUITE} check run on {sha}")
    } else {
        format!(
            "no successful {GATE_SUITE} check run on {sha} (seen: {})",
            seen.join(", ")
        )
    })
}

/// The gate manifest of L once found, attested, parsed and matched to L;
/// otherwise the reason it cannot be used.
fn checked_manifest(gate: Option<GateManifest>, sha: &str) -> Result<ReleaseManifest, String> {
    let gate =
        gate.ok_or_else(|| format!("no release-manifest.json in gate artefact dist-{sha}"))?;
    if let Attestation::Refused(reason) = gate.attestation {
        return Err(format!(
            "the attestation of release-manifest.json does not verify: {reason}"
        ));
    }
    let manifest = ReleaseManifest::from_json(&gate.text).map_err(|error| error.to_string())?;
    if manifest.fields().sha != sha {
        return Err(format!(
            "release-manifest.json is for {}, not {sha}",
            manifest.fields().sha
        ));
    }
    Ok(manifest)
}

fn p6(manifest: &Result<ReleaseManifest, String>) -> Outcome {
    let manifest = match manifest {
        Ok(manifest) => manifest,
        Err(reason) => return Outcome::Failed(reason.clone()),
    };
    let missing: Vec<&str> = PLATFORMS
        .iter()
        .map(|platform| platform.triple)
        .filter(|triple| {
            !manifest
                .fields()
                .artefacts
                .iter()
                .any(|artefact| artefact.target == *triple)
        })
        .collect();
    if missing.is_empty() {
        Outcome::Passed
    } else {
        Outcome::Failed(format!(
            "release-manifest.json lists no artefact for {}",
            missing.join(", ")
        ))
    }
}

fn p7(subject: &Subject<'_>, version: &ReleaseVersion) -> Result<Outcome, GitError> {
    let tag = format!("v{version}");
    Ok(match tag_commit(subject.repo, &tag)? {
        Some(commit) if commit != subject.sha => Outcome::Failed(format!(
            "tag {tag} points at {commit}, not at {}",
            subject.sha
        )),
        _ => Outcome::Passed,
    })
}

fn p8(
    version: &ReleaseVersion,
    served: Option<String>,
    manifest: Option<&Result<ReleaseManifest, String>>,
) -> Outcome {
    let Some(served) = served else {
        return Outcome::Passed;
    };
    let spec = format!("{MAIN_PACKAGE}@{version}");
    let manifest = match manifest {
        Some(Ok(manifest)) => manifest,
        Some(Err(reason)) => {
            return Outcome::Failed(format!(
                "npm serves {spec} with {served}, and no manifest to compare: {reason}"
            ));
        }
        None => {
            return Outcome::Failed(format!(
                "npm serves {spec} with {served}, and no manifest to compare"
            ));
        }
    };
    match manifest
        .fields()
        .npm
        .iter()
        .find(|package| package.name == MAIN_PACKAGE)
    {
        Some(package) if package.integrity == served => Outcome::Passed,
        Some(package) => Outcome::Failed(format!(
            "npm serves {spec} with {served}, the manifest has {}",
            package.integrity
        )),
        None => Outcome::Failed(format!(
            "npm serves {spec} with {served}, and the manifest lists no {MAIN_PACKAGE}"
        )),
    }
}

/// The commits of the pull request that carries L: those after the highest
/// release tag that is a proper ancestor of L, or all of L's history when
/// no such tag exists.
#[derive(Debug)]
struct PrRange {
    sha: String,
    base_tag: Option<String>,
}

impl PrRange {
    fn of(repo: &Path, sha: &str) -> Result<Self, GitError> {
        let tags = git_stdout(
            repo,
            &[
                "for-each-ref",
                &format!("--merged={sha}"),
                &format!("--no-contains={sha}"),
                "--format=%(refname:strip=2)",
                "refs/tags/v*",
            ],
        )?;
        let base_tag = tags
            .lines()
            .filter_map(|tag| {
                let version = semver::Version::parse(tag.strip_prefix('v')?).ok()?;
                Some((version, tag))
            })
            .max_by(|a, b| a.0.cmp(&b.0))
            .map(|(_, tag)| tag.to_owned());
        Ok(Self {
            sha: sha.to_owned(),
            base_tag,
        })
    }

    /// The commits of the range that touch any of `paths`, oldest first.
    fn commits_touching(&self, repo: &Path, paths: &[&str]) -> Result<Vec<String>, GitError> {
        let exclude = self
            .base_tag
            .as_ref()
            .map(|tag| format!("^refs/tags/{tag}"));
        let mut args = vec!["rev-list", "--reverse", "--full-history", self.sha.as_str()];
        args.extend(exclude.as_deref());
        args.push("--");
        args.extend(paths);
        Ok(git_stdout(repo, &args)?
            .lines()
            .map(str::to_owned)
            .collect())
    }
}

impl fmt::Display for PrRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.base_tag {
            Some(tag) => write!(f, "the range {tag}..{}", self.sha),
            None => write!(f, "the history of {}", self.sha),
        }
    }
}

fn commit_subject(repo: &Path, commit: &str) -> Result<String, GitError> {
    // rev-list prints a `commit <sha>` header line before the format.
    Ok(
        git_stdout(repo, &["rev-list", "-1", "--format=%s", commit])?
            .lines()
            .nth(1)
            .unwrap_or_default()
            .to_owned(),
    )
}

fn touched_paths(repo: &Path, commit: &str, paths: &[&str]) -> Result<Vec<String>, GitError> {
    let mut args = vec![
        "diff-tree",
        "--root",
        "--no-commit-id",
        "--name-only",
        "-r",
        commit,
        "--",
    ];
    args.extend(paths);
    Ok(git_stdout(repo, &args)?
        .lines()
        .map(str::to_owned)
        .collect())
}

/// Resolves `rev` to the full object id of a commit.
///
/// # Returns
///
/// `None` when `rev` names no commit.
///
/// # Errors
///
/// [`GitError`] when git cannot run or fails otherwise, for example outside
/// a repository.
pub fn resolve_commit(repo: &Path, rev: &str) -> Result<Option<String>, GitError> {
    let spec = format!("{rev}^{{commit}}");
    let args = [
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &spec,
    ];
    let output = git(repo, &args)?;
    match output.status.code() {
        Some(0) => Ok(Some(utf8(&args, output.stdout)?.trim().to_owned())),
        // --quiet turns an unknown revision into exit 1 with no message.
        Some(1) => Ok(None),
        _ => Err(git_failed(&args, &output)),
    }
}

/// The commit the tag `tag` points at.
///
/// # Returns
///
/// The full object id, or `None` when no such tag exists.
///
/// # Errors
///
/// [`GitError`] when git cannot run or fails otherwise.
pub fn tag_commit(repo: &Path, tag: &str) -> Result<Option<String>, GitError> {
    resolve_commit(repo, &format!("refs/tags/{tag}"))
}

fn is_ancestor(repo: &Path, ancestor: &str, descendant: &str) -> Result<bool, GitError> {
    let args = ["merge-base", "--is-ancestor", ancestor, descendant];
    let output = git(repo, &args)?;
    match output.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(git_failed(&args, &output)),
    }
}

/// The workspace version at the root of `tree`: `[workspace.package]
/// version` of `Cargo.toml`.
///
/// # Errors
///
/// A [`WorkspaceVersionError`] naming why no release version could be read.
pub fn workspace_version(tree: &Path) -> Result<ReleaseVersion, WorkspaceVersionError> {
    let text = std::fs::read_to_string(tree.join("Cargo.toml"))
        .map_err(|source| WorkspaceVersionError::Unreadable { source })?;
    let manifest: toml::Table = text.parse()?;
    let version = manifest
        .get("workspace")
        .and_then(|workspace| workspace.get("package"))
        .and_then(|package| package.get("version"))
        .and_then(toml::Value::as_str)
        .ok_or(WorkspaceVersionError::Missing)?;
    Ok(version.parse()?)
}

/// The workspace `Cargo.toml` holds no release version.
#[derive(Debug, thiserror::Error)]
pub enum WorkspaceVersionError {
    /// `Cargo.toml` is missing or not UTF-8 text.
    #[error("no workspace version: Cargo.toml cannot be read: {source}")]
    Unreadable {
        /// The read error.
        #[source]
        source: io::Error,
    },
    /// `Cargo.toml` is not TOML.
    #[error("no workspace version: Cargo.toml is not TOML: {0}")]
    NotToml(#[from] toml::de::Error),
    /// `Cargo.toml` has no string `[workspace.package] version`.
    #[error("no workspace version: Cargo.toml has no [workspace.package] version")]
    Missing,
    /// The version is not SemVer.
    #[error("the workspace version does not parse: {0}")]
    Invalid(#[from] VersionError),
}

/// The tree of one commit, extracted into a scratch folder that is removed
/// on drop, so checks read the commit itself and never a working tree.
#[derive(Debug)]
pub struct Tree {
    scratch: Scratch,
}

impl Tree {
    /// Extracts the tree of commit `sha` with `git archive`.
    ///
    /// # Errors
    ///
    /// [`GitError`] when git cannot run or fails, or the archive cannot be
    /// written to the scratch folder.
    pub fn extract(repo: &Path, sha: &str) -> Result<Self, GitError> {
        let scratch = Scratch::create().map_err(|source| GitError::Extract { source })?;
        let args = ["archive", "--format=tar", sha];
        let output = git(repo, &args)?;
        if !output.status.success() {
            return Err(git_failed(&args, &output));
        }
        tar::Archive::new(output.stdout.as_slice())
            .unpack(scratch.path())
            .map_err(|source| GitError::Extract { source })?;
        Ok(Self { scratch })
    }

    /// The top folder of the extracted tree.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.scratch.path()
    }
}

/// A fresh folder under the system temporary folder, removed with its
/// contents on drop.
#[derive(Debug)]
pub(crate) struct Scratch {
    path: PathBuf,
}

impl Scratch {
    pub(crate) fn create() -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        loop {
            let name = format!(
                "eawf-release-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            );
            let path = std::env::temp_dir().join(name);
            match std::fs::create_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                // A folder left by an earlier process with the same id.
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Removal is best effort: a leftover folder in the temporary folder
        // harms nothing, and a destructor cannot report.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn git(repo: &Path, args: &[&str]) -> Result<Output, GitError> {
    Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .map_err(|source| GitError::Unavailable { source })
}

fn git_stdout(repo: &Path, args: &[&str]) -> Result<String, GitError> {
    let output = git(repo, args)?;
    if !output.status.success() {
        return Err(git_failed(args, &output));
    }
    utf8(args, output.stdout)
}

fn utf8(args: &[&str], bytes: Vec<u8>) -> Result<String, GitError> {
    String::from_utf8(bytes).map_err(|_| GitError::NotUtf8 {
        command: format!("git {}", args.join(" ")),
    })
}

fn git_failed(args: &[&str], output: &Output) -> GitError {
    GitError::Failed {
        command: format!("git {}", args.join(" ")),
        status: output.status.code(),
        stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    }
}

/// git could not answer a question about the repository.
#[derive(Debug, thiserror::Error)]
pub enum GitError {
    /// git could not be started.
    #[error("git_unavailable: cannot run git: {source}")]
    Unavailable {
        /// The start error.
        #[source]
        source: io::Error,
    },
    /// git exited non-zero.
    #[error("git_failed: {command} exited with {status:?}: {stderr}")]
    Failed {
        /// The command line.
        command: String,
        /// The exit code, `None` when a signal ended git.
        status: Option<i32>,
        /// What git wrote to standard error.
        stderr: String,
    },
    /// git printed output that is not UTF-8.
    #[error("git_output_not_utf8: {command}")]
    NotUtf8 {
        /// The command line.
        command: String,
    },
    /// The archive of a commit could not be written to a scratch folder.
    #[error("git_extract_failed: {source}")]
    Extract {
        /// The file system error.
        #[source]
        source: io::Error,
    },
}

/// The preflight could not be computed: a source failed, which says nothing
/// about the release.
#[derive(Debug, thiserror::Error)]
pub enum PreflightError {
    /// git failed.
    #[error(transparent)]
    Git(#[from] GitError),
    /// The remote facts source failed.
    #[error(transparent)]
    Facts(#[from] FactsError),
}
