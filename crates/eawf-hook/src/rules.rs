//! The closed tier 1 rule table: every rule id a refusal or a boundary
//! decision may name, each with the tier that decides it, who it applies
//! to and the remedy a refusal under it carries. The ids of the form
//! `guard.<pattern>` are the hook guard's patterns; a rule record's
//! `guard:<pattern>` reference names the same row.

/// Who decides a boundary event, by its tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tier {
    /// Tier 1: a deterministic rule allows or denies.
    Rule,
    /// Tier 2: a fresh-context reviewer Run answers a request.
    Reviewer,
    /// Tier 3: the operator answers a structured question.
    Operator,
}

impl Tier {
    /// Returns the tier's number on the wire: 1, 2 or 3.
    #[must_use]
    pub const fn number(self) -> u8 {
        match self {
            Self::Rule => 1,
            Self::Reviewer => 2,
            Self::Operator => 3,
        }
    }

    /// Returns the tier numbered `number`, or `None` outside 1 to 3.
    #[must_use]
    pub const fn from_number(number: u8) -> Option<Self> {
        match number {
            1 => Some(Self::Rule),
            2 => Some(Self::Reviewer),
            3 => Some(Self::Operator),
            _ => None,
        }
    }
}

/// A kind of session a rule can apply to; the rule's match may narrow it
/// further, for example to `research` Runs or to unbound helpers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subject {
    /// An operator's own Claude Code or Codex session, judged by the hook.
    HostSession,
    /// A worker Run the hub launched inside the jail.
    WorkerRun,
    /// A gate or pre-commit hook the hub runs inside the jail.
    Gate,
}

/// One row of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    /// The rule id, `<family>.<name>`.
    pub id: &'static str,
    /// The tier that decides under the default `standard` profile; the
    /// profile may move a reviewed row to another tier.
    pub tier: Tier,
    /// The kinds of session the rule applies to.
    pub applies_to: &'static [Subject],
    /// The one sentence every refusal under the row carries. `None` for a
    /// row that only allows, and for a guard row, whose guard names the
    /// remedy of each refused call shape.
    pub remedy: Option<&'static str>,
}

/// One id of the table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RuleId {
    /// `egress.allow_list`: a `CONNECT` to a host in a class open for the
    /// Run.
    EgressAllowList,
    /// `egress.research_quota`: the first `CONNECT` to a new registrable
    /// domain while a `research` job is under its quota.
    EgressResearchQuota,
    /// `egress.open_web`: a `CONNECT` to a public `web` host under a sealed
    /// open-web grant.
    EgressOpenWeb,
    /// `egress.review_domain`: a new `web` domain past the quota, sent to
    /// review.
    EgressReviewDomain,
    /// `egress.default_deny`: a host in no class open for the Run.
    EgressDefaultDeny,
    /// `egress.git_remote`: the exact host of `origin`.
    EgressGitRemote,
    /// A loopback, link-local, private or metadata address, the host class
    /// `local`.
    EgressLocal,
    /// `egress.malformed`: a request line or host that does not parse.
    EgressMalformed,
    /// `fs.outside_writable`: a write outside the writable set.
    FsOutsideWritable,
    /// `fs.hub_storage`: a read or write of hub storage.
    FsHubStorage,
    /// `fs.config_write`: a write to CI, hook, agent-configuration or rule
    /// files the Task's write claim does not cover.
    FsConfigWrite,
    /// `fs.read_path`: a request for one more read-only path.
    FsReadPath,
    /// `git.write`: a git object, ref, hook or config write.
    GitWrite,
    /// `git.publish`: a push, a package publish, a release or a merge.
    GitPublish,
    /// `proc.privilege`: a privilege tool or a setuid gain.
    ProcPrivilege,
    /// `proc.container`: a container runtime or service manager.
    ProcContainer,
    /// `deps.add`: a dependency added to a manifest or lock file.
    DepsAdd,
    /// `hub.read_tool`: a hub-side read tool.
    HubReadTool,
    /// `repeat.denied`: a second request in one Run for something denied
    /// once.
    RepeatDenied,
    /// `guard.canonical_store_edit`: a write to the hub's state, or a
    /// removal of it.
    GuardCanonicalStoreEdit,
    /// `guard.out_of_root_worktree`: a worktree eawf did not create.
    GuardOutOfRootWorktree,
    /// `guard.foreign_worktree_mutation`: a managed worktree removed, moved
    /// or reset from outside eawf.
    GuardForeignWorktreeMutation,
    /// `guard.drifted_commit`: a commit or push from a folder outside the
    /// session's work tree.
    GuardDriftedCommit,
    /// `guard.hook_bypass`: a commit, merge or push that skips the git
    /// hooks.
    GuardHookBypass,
    /// `guard.protected_push`: a force push, a remote delete, or a push of
    /// a protected branch.
    GuardProtectedPush,
    /// `guard.helper_limit`: an unbound helper's tool call past its turn or
    /// token limit.
    GuardHelperLimit,
    /// `guard.eawf_config_edit`: a write to the user configuration file or
    /// the hub home.
    GuardEawfConfigEdit,
    /// `guard.unjudged`: a shell line the guard cannot judge.
    GuardUnjudged,
}

const WORKER: &[Subject] = &[Subject::WorkerRun];
const WORKER_AND_GATE: &[Subject] = &[Subject::WorkerRun, Subject::Gate];
const HOST: &[Subject] = &[Subject::HostSession];
const HOST_AND_WORKER: &[Subject] = &[Subject::HostSession, Subject::WorkerRun];

/// The remedy of every row a reviewer answers.
const AWAIT_REVIEW: &str = "wait for the review; the hub answers your request";

const fn row(
    id: &'static str,
    tier: Tier,
    applies_to: &'static [Subject],
    remedy: Option<&'static str>,
) -> Row {
    Row {
        id,
        tier,
        applies_to,
        remedy,
    }
}

impl RuleId {
    /// Every id of the table, in table order.
    pub const ALL: [Self; 28] = [
        Self::EgressAllowList,
        Self::EgressResearchQuota,
        Self::EgressOpenWeb,
        Self::EgressReviewDomain,
        Self::EgressDefaultDeny,
        Self::EgressGitRemote,
        Self::EgressLocal,
        Self::EgressMalformed,
        Self::FsOutsideWritable,
        Self::FsHubStorage,
        Self::FsConfigWrite,
        Self::FsReadPath,
        Self::GitWrite,
        Self::GitPublish,
        Self::ProcPrivilege,
        Self::ProcContainer,
        Self::DepsAdd,
        Self::HubReadTool,
        Self::RepeatDenied,
        Self::GuardCanonicalStoreEdit,
        Self::GuardOutOfRootWorktree,
        Self::GuardForeignWorktreeMutation,
        Self::GuardDriftedCommit,
        Self::GuardHookBypass,
        Self::GuardProtectedPush,
        Self::GuardHelperLimit,
        Self::GuardEawfConfigEdit,
        Self::GuardUnjudged,
    ];

    /// Returns the id's row of the table.
    #[must_use]
    pub const fn row(self) -> Row {
        use Tier::{Reviewer, Rule};
        match self {
            Self::EgressAllowList => row("egress.allow_list", Rule, WORKER_AND_GATE, None),
            Self::EgressResearchQuota => row("egress.research_quota", Rule, WORKER, None),
            Self::EgressOpenWeb => row("egress.open_web", Rule, WORKER, None),
            Self::EgressReviewDomain => {
                row("egress.review_domain", Reviewer, WORKER, Some(AWAIT_REVIEW))
            }
            Self::EgressDefaultDeny => row(
                "egress.default_deny",
                Rule,
                WORKER_AND_GATE,
                Some(
                    "use a host in an open class, or name the host and its purpose in your report",
                ),
            ),
            Self::EgressGitRemote => row(
                "egress.git_remote",
                Rule,
                WORKER_AND_GATE,
                Some(
                    "the hub fetches and pushes; for reading, use `api.github.com` or \
                     `raw.githubusercontent.com` when `origin` is on GitHub",
                ),
            ),
            Self::EgressLocal => row(
                "egress.local", // eawf: allow-leak
                Rule,
                WORKER_AND_GATE,
                Some("local and private addresses are never reachable from a jail"),
            ),
            Self::EgressMalformed => row(
                "egress.malformed",
                Rule,
                WORKER_AND_GATE,
                Some("send a CONNECT host:port request through the proxy variables"),
            ),
            Self::FsOutsideWritable => row(
                "fs.outside_writable",
                Rule,
                WORKER,
                Some("write inside your workspace, your home or the temporary directory"),
            ),
            Self::FsHubStorage => row(
                "fs.hub_storage",
                Rule,
                WORKER,
                Some("state changes go through the hub; list them in your report"),
            ),
            Self::FsConfigWrite => row(
                "fs.config_write",
                Reviewer,
                WORKER,
                Some("add the path to the Task's write claim, or wait for the review"),
            ),
            Self::FsReadPath => row("fs.read_path", Reviewer, WORKER, Some(AWAIT_REVIEW)),
            Self::GitWrite => row(
                "git.write",
                Rule,
                WORKER,
                Some("the hub records your changes; list them in your report"),
            ),
            Self::GitPublish => row(
                "git.publish",
                Rule,
                WORKER,
                Some("the hub publishes and merges under the operator's approval classes"),
            ),
            Self::ProcPrivilege => row(
                "proc.privilege",
                Rule,
                WORKER,
                Some("privilege tools do not work in the jail"),
            ),
            Self::ProcContainer => row(
                "proc.container",
                Rule,
                WORKER,
                Some("container runtimes are not reachable from the jail"),
            ),
            Self::DepsAdd => row("deps.add", Rule, WORKER, None),
            Self::HubReadTool => row("hub.read_tool", Rule, WORKER, None),
            Self::RepeatDenied => row(
                "repeat.denied",
                Reviewer,
                WORKER,
                Some("do not retry the same call; follow the first remedy"),
            ),
            Self::GuardCanonicalStoreEdit => row("guard.canonical_store_edit", Rule, HOST, None),
            Self::GuardOutOfRootWorktree => row("guard.out_of_root_worktree", Rule, HOST, None),
            Self::GuardForeignWorktreeMutation => {
                row("guard.foreign_worktree_mutation", Rule, HOST, None)
            }
            Self::GuardDriftedCommit => row("guard.drifted_commit", Rule, HOST, None),
            Self::GuardHookBypass => row("guard.hook_bypass", Rule, HOST_AND_WORKER, None),
            Self::GuardProtectedPush => row("guard.protected_push", Rule, HOST, None),
            Self::GuardHelperLimit => row("guard.helper_limit", Rule, HOST, None),
            Self::GuardEawfConfigEdit => row("guard.eawf_config_edit", Rule, HOST, None),
            Self::GuardUnjudged => row("guard.unjudged", Rule, HOST, None),
        }
    }

    /// Returns the id spelled `id`, or `None` when no row of the table has
    /// that id.
    #[must_use]
    pub fn parse(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|rule| rule.row().id == id)
    }
}
