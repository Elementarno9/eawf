//! The request and result types of the `repo` and `workspace` hub
//! operations: registering, moving, removing and handing over a
//! repository, and grouping repositories into workspaces.

use std::collections::BTreeMap;
use std::path::PathBuf;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::{DomainError, OkStatus};
use crate::keys::ProjectCode;
use crate::seal::UtcTimestamp;

/// The parameters of `repo.init`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoInitParams {
    /// The key a retried request repeats.
    pub idempotency_key: String,
    /// The client's working directory, absolute; any directory of the
    /// repository's main checkout.
    pub cwd: PathBuf,
    /// The project code; derived from the folder name when absent.
    #[serde(default)]
    pub code: Option<String>,
    /// The project name; the folder name when absent.
    #[serde(default)]
    pub name: Option<String>,
    /// The rule profiles; `core` is always among them.
    #[serde(default)]
    pub profiles: Vec<String>,
    /// The integration branch; when absent the branch `origin/HEAD` names,
    /// else `main`.
    #[serde(default)]
    pub integration_branch: Option<String>,
    /// The workspace to join or create.
    #[serde(default)]
    pub workspace: InitWorkspace,
    /// Whether to commit the two committed files after staging them.
    #[serde(default)]
    pub commit: bool,
    /// Whether to answer only the questions and their defaults.
    #[serde(default)]
    pub plan_only: bool,
    /// Whether to answer what would be written without writing.
    #[serde(default)]
    pub dry_run: bool,
}

/// The workspace choice of `repo.init`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum InitWorkspace {
    /// No workspace: the project code is the workspace key.
    #[default]
    None,
    /// Join the existing workspace of this key.
    Join(String),
    /// Create a workspace of this key with this repository as its member.
    Create(String),
}

/// The answer of `repo.init`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoInitAnswer {
    /// The registration, as written or as it would be.
    pub entry: RepoEntry,
    /// The class the tree had before the call.
    pub classified: Classified,
    /// The files written, relative to the main checkout, `/`-separated.
    pub files_written: Vec<String>,
    /// The files staged, relative to the main checkout, `/`-separated.
    pub staged: Vec<String>,
    /// The commit made, when one was asked for.
    pub commit: Option<String>,
    /// The questions and their defaults; only with `plan_only`.
    pub questions: Vec<InitQuestion>,
}

/// The class of a tree `repo.init` was asked about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub enum Classified {
    /// No `.ea/` of a known class: the call creates the project.
    NotManaged,
    /// A managed tree: the call registers it.
    Managed,
}

/// One question of `eawf init` with the default the hub computed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct InitQuestion {
    /// The parameter the answer fills, such as `code`.
    pub id: String,
    /// The default answer.
    pub default: String,
}

/// The parameters of `repo.add`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoAddParams {
    /// The key a retried request repeats.
    pub idempotency_key: String,
    /// Any directory of the repository, absolute; its main checkout is
    /// registered.
    pub path: PathBuf,
    /// The workspace to join.
    #[serde(default)]
    pub workspace: Option<String>,
}

/// The parameters of `repo.move`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoMoveParams {
    /// The key a retried request repeats.
    pub idempotency_key: String,
    /// The registered project code.
    pub code: ProjectCode,
    /// The new location, absolute.
    pub path: PathBuf,
}

/// The parameters of `repo.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoCodeParams {
    /// The key a retried request repeats.
    pub idempotency_key: String,
    /// The registered project code.
    pub code: ProjectCode,
}

/// The parameters of `repo.prune`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoPruneParams {
    /// The key a retried request repeats.
    pub idempotency_key: String,
    /// Whether to remove the missing entries, not only list them.
    #[serde(default)]
    pub yes: bool,
}

/// The parameters of `repo.handover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoHandoverParams {
    /// The key a retried request repeats.
    pub idempotency_key: String,
    /// The registered project code.
    pub code: ProjectCode,
    /// The instance to hand the repository to.
    pub to_instance: String,
    /// Whether to claim a repository whose owner is gone.
    #[serde(default)]
    pub force_orphan: bool,
}

/// A registration as the hub answers it. The paths are machine-local:
/// they go only to a client on this machine and are never exported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoEntry {
    /// The project code.
    pub code: ProjectCode,
    /// The machine identity of the repository: 16 lowercase hex digits
    /// of the sha256 of its common directory's canonical form.
    pub repo_id: String,
    /// The workspace; `None` means the project code is the workspace key.
    pub workspace: Option<ProjectCode>,
    /// The state computed for this answer.
    pub state: RepoState,
    /// The first registration on this instance.
    pub registered_at: UtcTimestamp,
    /// The main checkout.
    pub main_root: PathBuf,
    /// Git's common directory; `None` for a tree outside git.
    pub common_dir: Option<PathBuf>,
}

/// The state of a registration, computed on each answer; the registry
/// stores none.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum RepoState {
    /// The writer runs and recovery is done.
    Ready,
    /// The writer's recovery runs.
    Recovering,
    /// No writer runs: no request has touched the repository yet.
    Idle,
    /// The main checkout is gone.
    Missing,
}

/// The answer of `repo.remove`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoRemoveAnswer {
    /// The project code.
    pub code: ProjectCode,
    /// Whether the entry was removed.
    pub removed: bool,
    /// The live Runs and open questions that kept it.
    pub blockers: Vec<Blocker>,
}

/// The answer of `repo.prune`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoPruneAnswer {
    /// The entries whose main checkout is gone.
    pub missing: Vec<ProjectCode>,
    /// The entries removed; empty unless `yes` was given.
    pub removed: Vec<ProjectCode>,
}

/// The answer of `repo.handover`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepoHandoverAnswer {
    /// The project code.
    pub code: ProjectCode,
    /// The instance that owned the repository.
    pub from_instance: String,
    /// The instance that owns it once the hand-over is done.
    pub to_instance: String,
    /// Whether `owner.json` names the target.
    pub done: bool,
    /// The live Runs and open questions that kept it.
    pub blockers: Vec<Blocker>,
}

/// A live Run or an open question that blocks a removal or a hand-over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Blocker {
    /// What blocks.
    pub kind: BlockerKind,
    /// Its key.
    pub key: String,
}

/// The kind of a [`Blocker`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BlockerKind {
    /// A Run that is not terminal.
    Run,
    /// An open question.
    Question,
}

/// The parameters of `workspace.add`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceCreateParams {
    /// The key a retried request repeats.
    pub idempotency_key: String,
    /// The workspace to create.
    pub record: WorkspaceRecord,
}

/// A workspace as a request names it; the key and the members are checked
/// by the operation, so each failure gets its own refusal code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceRecord {
    /// The workspace key, of the project-code shape.
    pub key: String,
    /// The display title, at most 72 characters.
    #[serde(default)]
    pub title: Option<String>,
    /// The project codes of the members, at least one.
    pub members: Vec<String>,
}

/// The parameters of `workspace.member`: members to add and to remove.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceMembershipParams {
    /// The key a retried request repeats.
    pub idempotency_key: String,
    /// The workspace to change.
    pub key: String,
    /// Project codes to add.
    #[serde(default)]
    pub add: Vec<String>,
    /// Project codes to remove.
    #[serde(default)]
    pub remove: Vec<String>,
}

/// The answer of `workspace.add` and `workspace.member`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceResult {
    /// The workspace as written; after its last member left, the record
    /// as it was deleted, with no member.
    pub workspace: WorkspaceView,
    /// The domain envelope of the change.
    pub envelope: DomainEnvelope,
    /// Whether this answer repeats the first answer to the same key.
    pub replayed: bool,
}

/// The one answer shape of a domain operation that went through.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DomainEnvelope {
    /// Always `ok`: a refusal is answered without an envelope.
    pub status: OkStatus,
    /// The operation, such as `workspace.add`.
    pub operation: String,
    /// The subject's revision before; a registry record has none.
    pub revision_before: Option<u64>,
    /// The subject's revision after; a registry record has none.
    pub revision_after: Option<u64>,
    /// The receipt of the change; none for a registry change.
    pub result: Option<Value>,
    /// Non-fatal notes.
    pub warnings: Vec<String>,
    /// Always empty.
    pub errors: Vec<DomainError>,
    /// Named references a client may follow.
    pub links: BTreeMap<String, String>,
}

/// A workspace as the hub answers it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceView {
    /// The workspace key, the workspace segment of its members' URNs.
    pub key: ProjectCode,
    /// The display title, at most 72 characters.
    pub title: Option<String>,
    /// The charter text folded in from a group folder's Track; `None` for
    /// a workspace an operation made.
    pub charter: Option<String>,
    /// The project codes of the members, sorted; empty once the last
    /// member left and the workspace was deleted.
    pub members: Vec<ProjectCode>,
}
