//! The request and answer of `release.show`, and the release cache file
//! it reads: one `<version>.json` per release in the repository's local
//! release folder, written by the hub only and never committed.

use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::seal::Version;

/// The request of `release.show`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseShowParams {
    /// The absolute working directory of the client, which selects the
    /// repository.
    pub cwd: PathBuf,
    /// The release to show; `None` shows the newest by version precedence.
    #[serde(default)]
    pub version: Option<Version>,
}

/// The answer of `release.show`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseView {
    /// The release, its targets aside.
    pub release: Release,
    /// The release's record key, `REL-<version>`.
    pub release_record_id: String,
    /// Where each release target stands.
    pub targets: Vec<TargetObservation>,
}

/// One release as its cache file records it, the targets aside.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Release {
    /// The released version.
    pub version: Version,
    /// The landed commit the release was built from.
    pub sha: String,
    /// The release tag, such as `v0.1.0`.
    pub tag: String,
    /// The gate run that tested the commit.
    pub gate: GateRun,
    /// The digest of the release manifest; `None` for target `tag`.
    pub manifest_digest: Option<String>,
    /// The approval the release was published under.
    pub approval: ReleaseApproval,
    /// The Windows jail run; `None` when none ran.
    pub windows_jail: Option<WindowsJail>,
    /// The release steps run so far, in order.
    pub steps: Vec<ReleaseStep>,
}

/// The release cache file: [`Release`] and the targets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseCacheFile {
    /// The released version.
    pub version: Version,
    /// The landed commit the release was built from.
    pub sha: String,
    /// The release tag.
    pub tag: String,
    /// The gate run that tested the commit.
    pub gate: GateRun,
    /// The digest of the release manifest; `None` for target `tag`.
    pub manifest_digest: Option<String>,
    /// The approval the release was published under.
    pub approval: ReleaseApproval,
    /// The Windows jail run; `None` when none ran.
    pub windows_jail: Option<WindowsJail>,
    /// Where each release target stands.
    pub targets: Vec<TargetObservation>,
    /// The release steps run so far, in order.
    pub steps: Vec<ReleaseStep>,
}

/// The gate run of a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GateRun {
    /// The CI run id.
    pub run_id: String,
    /// The run's conclusion, such as `success`.
    pub conclusion: String,
}

/// The approval of a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseApproval {
    /// Who approved.
    pub principal: String,
    /// The question the approval answered.
    pub question_id: String,
    /// When, RFC 3339.
    pub approved_at: String,
    /// `asked`, `with_accept` or `setting`.
    pub class: ApprovalClass,
    /// The digest of the approved inputs.
    pub approval_digest: String,
}

/// How a release approval was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalClass {
    /// The operator answered the release question.
    Asked,
    /// The operator approved it together with the acceptance.
    WithAccept,
    /// A setting pre-approved it.
    Setting,
}

/// The Windows jail run of a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WindowsJail {
    /// The commit the run tested.
    pub sha: String,
    /// The Windows build it ran on.
    pub windows_build: String,
    /// The run's exit status.
    pub exit: i32,
    /// When it ran, RFC 3339.
    pub at: String,
}

/// Where one release target stands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TargetObservation {
    /// The target's name, such as `github` or `npm`.
    pub name: String,
    /// Where it stands.
    pub status: TargetStatus,
    /// Where it serves the release; `None` before it does.
    pub url: Option<String>,
    /// When it was last observed, RFC 3339; `None` before any observation.
    pub observed_at: Option<String>,
}

/// The publication state of one release target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TargetStatus {
    /// Nothing published yet.
    Pending,
    /// A draft is prepared.
    Draft,
    /// Staged for publication.
    Staged,
    /// Published, not yet seen serving.
    Published,
    /// Seen serving the release.
    Observed,
    /// The publication failed.
    Failed,
}

/// One step of a release.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseStep {
    /// The step, such as `preflight` or `publish`.
    pub step: String,
    /// Where it stands.
    pub status: String,
    /// When it reached that status, RFC 3339.
    pub at: String,
}

impl From<ReleaseCacheFile> for ReleaseView {
    fn from(file: ReleaseCacheFile) -> Self {
        let release_record_id = format!("REL-{}", file.version);
        Self {
            release: Release {
                version: file.version,
                sha: file.sha,
                tag: file.tag,
                gate: file.gate,
                manifest_digest: file.manifest_digest,
                approval: file.approval,
                windows_jail: file.windows_jail,
                steps: file.steps,
            },
            release_record_id,
            targets: file.targets,
        }
    }
}
