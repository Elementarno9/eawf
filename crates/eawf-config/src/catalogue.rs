//! The built-in settings catalogue: the closed set of 78 configuration
//! keys, each with its type, default, scope, layers, guard, reader and the
//! Batch that builds that reader, plus the renamed and retired key lists.
//!
//! A key whose name holds `<p>` stands for one key per provider, `claude`
//! and `codex`. A key ships only with a named reader; a key with none is
//! dropped rather than kept for later.

use DefaultValue::{Derived, Literal, PerProvider, Unset};
use Group::{
    Approvals, DispatchRouting, Hub, Jail, Projects, Questions, RulesMemory, StatuslineConsole,
    TelemetryReflect, VcsRelease,
};
use Stage::{
    S1Batch1, S1Batch2, S1Batch6, S2Batch1, S2Batch1b, S2Batch2, S2Batch3, S2Batch4, S2Batch4a,
    S2Batch5, S2Batch6, S3Batch3, S3Batch4, S3Batch6,
};
use ValueType::{Bool, Choice, ChoiceList};

/// The catalogue the build ships.
pub const CATALOGUE: Catalogue<'static> = Catalogue {
    settings: &SETTINGS,
    renamed: &[],
    retired: &[],
};

/// A settings catalogue. Only [`CATALOGUE`] is built in; a test builds its
/// own to prove that a gate fires.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Catalogue<'a> {
    /// Every key, in the order of the groups.
    pub settings: &'a [Setting],
    /// Keys that load under a new name.
    pub renamed: &'a [Renamed],
    /// Keys that fail the load.
    pub retired: &'a [Retired],
}

/// One catalogue key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setting {
    /// The dotted key, such as `approvals.accept`.
    pub key: &'static str,
    /// The group the key is listed under.
    pub group: Group,
    /// The type and allowed values.
    pub value_type: ValueType,
    /// The built-in value.
    pub default: DefaultValue,
    /// Which layers may set it, and how.
    pub scope: Scope,
    /// The layers that may hold it.
    pub layers: &'static [Layer],
    /// Whether it is guarded, user-only or neither.
    pub guard: Guard,
    /// The function that reads it.
    pub reader: &'static str,
    /// The Batch that builds the reader.
    pub stage: Stage,
}

/// A key that loads under a new name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Renamed {
    /// The old key.
    pub old: &'static str,
    /// The key its value maps to.
    pub new: &'static str,
    /// The release that renamed it.
    pub since: &'static str,
}

/// A key that fails the load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retired {
    /// The removed key.
    pub key: &'static str,
    /// Why it was removed.
    pub reason: &'static str,
    /// The release that removed it.
    pub since: &'static str,
}

/// The ten groups of the catalogue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Group {
    /// Hub and capacity.
    Hub,
    /// Projects.
    Projects,
    /// Approvals.
    Approvals,
    /// Questions.
    Questions,
    /// Dispatch and routing.
    DispatchRouting,
    /// Jail.
    Jail,
    /// Rules and memory.
    RulesMemory,
    /// Version control and release.
    VcsRelease,
    /// Status line and console.
    StatuslineConsole,
    /// Telemetry and reflect.
    TelemetryReflect,
}

/// Which layers may set a key, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    /// Project policy shared through git: user as a default, repository and
    /// local.
    Repo,
    /// Machine, account, identity, spend and agent write roots: user only.
    User,
    /// Display preferences: user and local.
    Personal,
    /// Pre-approves an action or widens what an agent may do: the user
    /// layer sets the loosest allowed value, repository and local only
    /// tighten.
    Guarded,
}

/// A layer that may hold a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Layer {
    /// The user file.
    User,
    /// A `projects.<CODE>` table of the user file.
    Project,
    /// The repository file `.ea/config.toml`.
    Repository,
    /// The local file `.ea/local/config.toml`.
    Local,
    /// A named environment variable.
    Env,
}

/// The guard column of the catalogue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Guard {
    /// Resolved by the ratchet: repository and local only tighten.
    Guarded,
    /// Only the user file may set it.
    UserOnly,
    /// Neither.
    No,
}

/// The Batch that builds a key's reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stage {
    /// The release jobs of the first core Batch.
    S1Batch1,
    /// `eawf-config` itself.
    S1Batch2,
    /// The command line and the hook binary.
    S1Batch6,
    /// Workers, admission and supervision.
    S2Batch1,
    /// The `cli` Claude worker driver.
    S2Batch1b,
    /// The jail, the egress proxy and the budget interlock.
    S2Batch2,
    /// Rules, memory and routing.
    S2Batch3,
    /// Skills, agent roles and skill jobs.
    S2Batch4,
    /// Telemetry.
    S2Batch4a,
    /// Questions and approvals.
    S2Batch5,
    /// `eawf-git`.
    S2Batch6,
    /// Reflect.
    S3Batch3,
    /// The console.
    S3Batch4,
    /// The status line additions.
    S3Batch6,
}

/// The type and allowed values of a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueType {
    /// `true` or `false`.
    Bool,
    /// An integer inside `min..=max`; no upper bound when `max` is `None`.
    Integer {
        /// The lowest allowed value.
        min: i64,
        /// The highest allowed value.
        max: Option<i64>,
    },
    /// One of the listed strings.
    Choice(&'static [&'static str]),
    /// One of the listed strings, which differ per provider.
    ProviderChoice {
        /// The values for `claude`.
        claude: &'static [&'static str],
        /// The values for `codex`.
        codex: &'static [&'static str],
    },
    /// A list of the listed strings.
    ChoiceList(&'static [&'static str]),
    /// `"<N>.0"` in the repository file; the literal `"2.0"` in the user
    /// and local files.
    SchemaVersion,
    /// One capital, then 1 to 15 capitals, digits, `_` or `-`.
    ProjectCode,
    /// An operator principal, `OP-<NNNN>`.
    OperatorKey,
    /// A string of at most `max_chars` characters.
    Text {
        /// The longest allowed length, in characters.
        max_chars: usize,
    },
    /// A branch name that `git check-ref-format --branch` accepts.
    BranchName,
    /// An absolute directory path, or one that starts with `~/`.
    DirectoryPath,
    /// A non-empty list of model ids.
    ModelIds,
    /// A list of host names or `*.<domain>` patterns, without scheme or
    /// port.
    HostPatterns,
    /// A list of built-in rule profile ids.
    Profiles,
    /// A map of a role or `*` to a list of tool names.
    RoleTools,
    /// A map of a route selector to one route or a list of routes.
    Routes,
    /// `{on, to}`: the launch failures that reroute and the providers to
    /// reroute to.
    Fallback,
    /// A map of a usage-report limit label to a number above 0 and at most
    /// 1.
    LimitScales,
    /// A map of a model id to `{rates, effective_from, note}`.
    PriceOverrides,
}

/// The built-in value of a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultValue {
    /// None: the key stays unset until a layer sets it.
    Unset,
    /// A TOML literal.
    Literal(&'static str),
    /// A TOML literal per provider; `None` leaves that provider's key
    /// unset.
    PerProvider {
        /// The value for `claude`.
        claude: Option<&'static str>,
        /// The value for `codex`.
        codex: Option<&'static str>,
    },
    /// Computed where the key is read, as described.
    Derived(&'static str),
}

const U: &[Layer] = &[Layer::User];
const R: &[Layer] = &[Layer::Repository];
const URL: &[Layer] = &[Layer::User, Layer::Repository, Layer::Local];
const URL_ENV: &[Layer] = &[Layer::User, Layer::Repository, Layer::Local, Layer::Env];
const UL: &[Layer] = &[Layer::User, Layer::Local];
const UL_ENV: &[Layer] = &[Layer::User, Layer::Local, Layer::Env];
const UPRL: &[Layer] = &[Layer::User, Layer::Project, Layer::Repository, Layer::Local];

const ASK_AUTO: &[&str] = &["ask", "auto"];
const PROVIDERS: &[&str] = &["claude", "codex"];
const AT_LEAST_ONE: ValueType = ValueType::Integer { min: 1, max: None };

const fn range(min: i64, max: i64) -> ValueType {
    ValueType::Integer {
        min,
        max: Some(max),
    }
}

/// A repository key, `U R L`.
const fn repo(
    key: &'static str,
    group: Group,
    value_type: ValueType,
    default: DefaultValue,
    reader: &'static str,
    stage: Stage,
) -> Setting {
    Setting {
        key,
        group,
        value_type,
        default,
        scope: Scope::Repo,
        layers: URL,
        guard: Guard::No,
        reader,
        stage,
    }
}

/// A user-only key, `U`.
const fn user(
    key: &'static str,
    group: Group,
    value_type: ValueType,
    default: DefaultValue,
    reader: &'static str,
    stage: Stage,
) -> Setting {
    Setting {
        key,
        group,
        value_type,
        default,
        scope: Scope::User,
        layers: U,
        guard: Guard::UserOnly,
        reader,
        stage,
    }
}

/// A personal key, `U L`.
const fn personal(
    key: &'static str,
    group: Group,
    value_type: ValueType,
    default: DefaultValue,
    reader: &'static str,
    stage: Stage,
) -> Setting {
    Setting {
        key,
        group,
        value_type,
        default,
        scope: Scope::Personal,
        layers: UL,
        guard: Guard::No,
        reader,
        stage,
    }
}

/// A guarded key, `U P`, with `R L` only tightening.
const fn guarded(
    key: &'static str,
    group: Group,
    value_type: ValueType,
    default: DefaultValue,
    reader: &'static str,
    stage: Stage,
) -> Setting {
    Setting {
        key,
        group,
        value_type,
        default,
        scope: Scope::Guarded,
        layers: UPRL,
        guard: Guard::Guarded,
        reader,
        stage,
    }
}

/// Returns `setting` with its layers replaced, for the few keys whose
/// layers differ from their scope's usual set.
const fn with_layers(setting: Setting, layers: &'static [Layer]) -> Setting {
    Setting { layers, ..setting }
}

/// The built-in routing table.
const BUILTIN_ROUTES: &str = concat!(
    "{ ",
    "default = { provider = \"claude\", model = \"claude-opus-5-5\", effort = \"high\" }, ",
    "research = { provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"high\" }, ",
    "implement = { provider = \"claude\", model = \"claude-opus-5-5\", effort = \"high\" }, ",
    "\"implement@XS\" = { provider = \"claude\", model = \"claude-sonnet-5-5\", effort = \"medium\" }, ",
    "\"implement@S\" = { provider = \"claude\", model = \"claude-sonnet-5-5\", effort = \"medium\" }, ",
    "\"review/auditor\" = { provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"high\" }, ",
    "review = [",
    "{ provider = \"claude\", model = \"claude-opus-5-5\", effort = \"high\" }, ",
    "{ provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"high\" }",
    "] }",
);

const SETTINGS: [Setting; 78] = [
    // Hub and capacity.
    user(
        "hub.max_runs",
        Hub,
        AT_LEAST_ONE,
        Literal("4"),
        "eawf-hub scheduler: Run admission",
        S2Batch1,
    ),
    user(
        "hub.auto_certify",
        Hub,
        Bool,
        Literal("true"),
        "eawf-hub runtime certifier probe",
        S2Batch1,
    ),
    user(
        "operator.principal",
        Hub,
        ValueType::OperatorKey,
        Unset,
        "eawf-hub: stamping of approvals and answers",
        S2Batch5,
    ),
    user(
        "budget.inflight_tokens",
        Hub,
        AT_LEAST_ONE,
        Literal("4000000"),
        "eawf-hub budget interlock",
        S2Batch2,
    ),
    // Projects.
    repo(
        "schema_version",
        Projects,
        ValueType::SchemaVersion,
        Literal("\"2.0\""),
        "eawf_config::load::store_format",
        S1Batch2,
    ),
    with_layers(
        repo(
            "project.code",
            Projects,
            ValueType::ProjectCode,
            Unset,
            "eawf_config::model::RepositoryFile::urn_scope",
            S1Batch2,
        ),
        R,
    ),
    with_layers(
        repo(
            "project.name",
            Projects,
            ValueType::Text { max_chars: 72 },
            Derived("the value of project.code"),
            "eawf-cli: eawf status header",
            S1Batch6,
        ),
        R,
    ),
    // Approvals.
    guarded(
        "approvals.plan",
        Approvals,
        Choice(&["ask", "auto_patch"]),
        Literal("\"ask\""),
        "eawf-hub approval classifier on plan submit",
        S2Batch5,
    ),
    guarded(
        "approvals.plan_auto_max_eu",
        Approvals,
        range(1, 40),
        Literal("8"),
        "eawf-hub patch classifier",
        S2Batch5,
    ),
    guarded(
        "approvals.ship_open",
        Approvals,
        Choice(ASK_AUTO),
        Literal("\"auto\""),
        "eawf-hub: check before ship open pushes",
        S2Batch5,
    ),
    guarded(
        "approvals.accept",
        Approvals,
        Choice(&["ask", "auto_when_green"]),
        Literal("\"ask\""),
        "eawf-hub acceptance question",
        S2Batch5,
    ),
    guarded(
        "approvals.prerelease",
        Approvals,
        Choice(&["ask", "with_accept", "auto"]),
        Literal("\"with_accept\""),
        "eawf-hub acceptance question builder",
        S2Batch5,
    ),
    guarded(
        "approvals.forks",
        Approvals,
        Choice(&["ask", "recommended_after"]),
        Literal("\"ask\""),
        "eawf-hub question timer",
        S2Batch5,
    ),
    guarded(
        "approvals.forks_window_minutes",
        Approvals,
        range(5, 1440),
        Literal("30"),
        "eawf-hub question timer",
        S2Batch5,
    ),
    guarded(
        "approvals.fix_loop.max_rounds",
        Approvals,
        range(1, 6),
        Literal("3"),
        "eawf-hub fix loop",
        S2Batch5,
    ),
    guarded(
        "approvals.fix_loop.effort_percent",
        Approvals,
        range(0, 100),
        Literal("25"),
        "eawf-hub fix loop allowance",
        S2Batch5,
    ),
    guarded(
        "approvals.budget_overrun",
        Approvals,
        Choice(&["ask", "pause"]),
        Literal("\"ask\""),
        "eawf-hub budget interlock: overrun answer",
        S2Batch5,
    ),
    // Questions.
    personal(
        "questions.bulk.accept_recommended",
        Questions,
        Bool,
        Literal("true"),
        "eawf-hub question renderer",
        S2Batch5,
    ),
    personal(
        "questions.delivery",
        Questions,
        Choice(&["session", "console", "both"]),
        Literal("\"both\""),
        "eawf-hub question router",
        S2Batch5,
    ),
    user(
        "questions.page.publish",
        Questions,
        Choice(&["never", "host"]),
        Literal("\"never\""),
        "question skill settings",
        S2Batch5,
    ),
    // Dispatch and routing.
    repo(
        "dispatch.driver",
        DispatchRouting,
        Choice(&["hub", "session"]),
        Literal("\"hub\""),
        "dispatch skill and eawf-hub Batch loop",
        S2Batch5,
    ),
    repo(
        "routing.routes",
        DispatchRouting,
        ValueType::Routes,
        Literal(BUILTIN_ROUTES),
        "eawf-hub::route::resolve",
        S2Batch3,
    ),
    repo(
        "routing.fallback",
        DispatchRouting,
        ValueType::Fallback,
        Literal("{ on = [\"rate_limited\", \"unavailable\"], to = [\"codex\", \"claude\"] }"),
        "eawf-hub scheduler: fallback and reroute",
        S2Batch3,
    ),
    user(
        "providers.<p>.models",
        DispatchRouting,
        ValueType::ModelIds,
        PerProvider {
            claude: Some("[\"claude-opus-5-5\", \"claude-sonnet-5-5\", \"claude-haiku-5-5\"]"),
            codex: Some("[\"gpt-6.1-sol\", \"gpt-6.1-terra\"]"),
        },
        "eawf-hub route validation at load",
        S2Batch3,
    ),
    user(
        "providers.<p>.stall_seconds",
        DispatchRouting,
        ValueType::Integer { min: 60, max: None },
        Literal("600"),
        "eawf-hub Run supervisor: stall mark",
        S2Batch1,
    ),
    user(
        "providers.<p>.wall_seconds",
        DispatchRouting,
        ValueType::Integer {
            min: 300,
            max: None,
        },
        Literal("3600"),
        "eawf-hub Run supervisor: deadline",
        S2Batch1,
    ),
    user(
        "providers.claude.permission_wait_seconds",
        DispatchRouting,
        range(1, 120),
        Literal("20"),
        "eawf-hook permission wait",
        S1Batch6,
    ),
    user(
        "accounts.<p>.auth",
        DispatchRouting,
        ValueType::ProviderChoice {
            claude: &["subscription", "api_key", "none"],
            codex: &["subscription", "api_key"],
        },
        PerProvider {
            claude: None,
            codex: Some("\"subscription\""),
        },
        "eawf-hub worker launch preflight",
        S2Batch1,
    ),
    user(
        "providers.claude.driver",
        DispatchRouting,
        Choice(&["sdk", "cli"]),
        Literal("\"sdk\""),
        "eawf-hub Run supervisor: Claude driver pick",
        S2Batch1b,
    ),
    guarded(
        "agents.extra_tools",
        DispatchRouting,
        ValueType::RoleTools,
        Literal("{}"),
        "agent definition rendering",
        S2Batch4,
    ),
    guarded(
        "dispatch.helper_max_turns",
        DispatchRouting,
        AT_LEAST_ONE,
        Literal("40"),
        "eawf-hub unbound helper launch",
        S2Batch4,
    ),
    guarded(
        "dispatch.helper_max_tokens",
        DispatchRouting,
        AT_LEAST_ONE,
        Literal("400000"),
        "eawf-hub unbound helper launch",
        S2Batch4,
    ),
    guarded(
        "research.default_rounds",
        DispatchRouting,
        range(1, 6),
        Literal("3"),
        "eawf-hub skill job argument resolver",
        S2Batch4,
    ),
    guarded(
        "research.reviewers",
        DispatchRouting,
        range(1, 4),
        Literal("2"),
        "eawf-hub skill job argument resolver",
        S2Batch4,
    ),
    guarded(
        "research.agent_count",
        DispatchRouting,
        range(1, 16),
        Literal("4"),
        "eawf-hub skill job argument resolver",
        S2Batch4,
    ),
    // Jail.
    guarded(
        "jail.profile",
        Jail,
        Choice(&["strict", "standard", "trusting"]),
        Literal("\"standard\""),
        "eawf-jail policy compiler",
        S2Batch2,
    ),
    guarded(
        "network.allow.run",
        Jail,
        ValueType::HostPatterns,
        Literal("[]"),
        "egress proxy: worker Run",
        S2Batch2,
    ),
    guarded(
        "network.allow.gate",
        Jail,
        ValueType::HostPatterns,
        Literal("[]"),
        "egress proxy: gate phase",
        S2Batch2,
    ),
    user(
        "local.scratch_root",
        Jail,
        ValueType::DirectoryPath,
        Derived("<hub home>/scratch"),
        "spike skill write root",
        S2Batch4,
    ),
    // Rules and memory.
    repo(
        "rules.profiles",
        RulesMemory,
        ValueType::Profiles,
        Literal("[\"core\"]"),
        "eawf-rules::compose",
        S2Batch3,
    ),
    repo(
        "rules.budget.always_bytes",
        RulesMemory,
        AT_LEAST_ONE,
        Literal("8192"),
        "eawf-rules renderer: always tier",
        S2Batch3,
    ),
    repo(
        "rules.budget.pack_bytes",
        RulesMemory,
        AT_LEAST_ONE,
        Literal("4096"),
        "eawf-rules renderer: activity pack and role body",
        S2Batch3,
    ),
    repo(
        "rules.budget.trigger_bytes",
        RulesMemory,
        AT_LEAST_ONE,
        Literal("1500"),
        "eawf-rules renderer: on_trigger delivery",
        S2Batch3,
    ),
    repo(
        "rules.budget.delta_bytes",
        RulesMemory,
        AT_LEAST_ONE,
        Literal("2000"),
        "eawf-rules renderer: mid-session delta",
        S2Batch3,
    ),
    repo(
        "rules.budget.run_bytes",
        RulesMemory,
        AT_LEAST_ONE,
        Literal("16384"),
        "eawf-rules renderer: Run projection",
        S2Batch3,
    ),
    repo(
        "rules.review.every_days",
        RulesMemory,
        AT_LEAST_ONE,
        Literal("30"),
        "rule review job",
        S2Batch3,
    ),
    guarded(
        "rules.review.apply_idle",
        RulesMemory,
        Choice(ASK_AUTO),
        Literal("\"ask\""),
        "rule review job: idle rule retirement",
        S2Batch3,
    ),
    repo(
        "memory.budget.index_bytes",
        RulesMemory,
        AT_LEAST_ONE,
        Literal("4096"),
        "memory selection: index lines",
        S2Batch3,
    ),
    repo(
        "memory.budget.body_bytes",
        RulesMemory,
        AT_LEAST_ONE,
        Literal("2048"),
        "memory selection: note bodies",
        S2Batch3,
    ),
    guarded(
        "memory.approve.project",
        RulesMemory,
        Choice(ASK_AUTO),
        Literal("\"auto\""),
        "memory consolidation apply",
        S2Batch3,
    ),
    guarded(
        "memory.approve.behaviour",
        RulesMemory,
        Choice(ASK_AUTO),
        Literal("\"ask\""),
        "memory consolidation apply",
        S2Batch3,
    ),
    guarded(
        "memory.approve.retire",
        RulesMemory,
        Choice(ASK_AUTO),
        Literal("\"auto\""),
        "memory consolidation apply",
        S2Batch3,
    ),
    guarded(
        "memory.approve.widen",
        RulesMemory,
        Choice(ASK_AUTO),
        Literal("\"ask\""),
        "memory consolidation apply",
        S2Batch3,
    ),
    repo(
        "memory.runs.scopes",
        RulesMemory,
        ChoiceList(&["user", "workspace", "project", "track", "role"]),
        Literal("[\"workspace\", \"project\", \"track\", \"role\"]"),
        "memory selection for a worker",
        S2Batch3,
    ),
    guarded(
        "memory.consolidate.max_tokens",
        RulesMemory,
        AT_LEAST_ONE,
        Literal("200000"),
        "memory consolidation Run budget",
        S2Batch3,
    ),
    user(
        "memory.providers",
        RulesMemory,
        ChoiceList(PROVIDERS),
        Unset,
        "memory projection",
        S2Batch3,
    ),
    user(
        "memory.mirror.hosts",
        RulesMemory,
        ChoiceList(PROVIDERS),
        Literal("[]"),
        "eawf-hub memory mirror job",
        S2Batch3,
    ),
    // Version control and release.
    repo(
        "vcs.integration_branch",
        VcsRelease,
        ValueType::BranchName,
        Derived("detected by eawf init; main when no file names one"),
        "eawf_release::repo_config::RepoConfig::read",
        S1Batch1,
    ),
    repo(
        "vcs.release_branch",
        VcsRelease,
        ValueType::BranchName,
        Unset,
        "eawf_release::repo_config::RepoConfig::read",
        S1Batch1,
    ),
    repo(
        "vcs.accept_via",
        VcsRelease,
        Choice(&["push", "host_merge", "observe"]),
        Literal("\"push\""),
        "eawf-git acceptance step",
        S2Batch6,
    ),
    repo(
        "vcs.merge_method",
        VcsRelease,
        Choice(&["squash", "rebase", "merge"]),
        Literal("\"squash\""),
        "eawf-git host merge call",
        S2Batch6,
    ),
    repo(
        "vcs.host",
        VcsRelease,
        Choice(&["github", "none"]),
        Literal("\"github\""),
        "eawf-git host trait",
        S2Batch6,
    ),
    repo(
        "release.targets",
        VcsRelease,
        ChoiceList(&["github", "npm", "tag"]),
        Literal("[]"),
        "eawf_release::repo_config::RepoConfig::read",
        S1Batch1,
    ),
    with_layers(
        repo(
            "vcs.coauthor.mode",
            VcsRelease,
            Choice(&["runtime", "disabled"]),
            Literal("\"runtime\""),
            "eawf-git trailer writer",
            S2Batch6,
        ),
        URL_ENV,
    ),
    repo(
        "vcs.coauthor.require_trailer",
        VcsRelease,
        Bool,
        Literal("true"),
        "eawf-git trailer lint",
        S2Batch6,
    ),
    // Status line and console.
    with_layers(
        personal(
            "statusline.theme",
            StatuslineConsole,
            Choice(&[
                "ansi",
                "catppuccin-latte",
                "catppuccin-frappe",
                "catppuccin-macchiato",
                "catppuccin-mocha",
                "none",
            ]),
            Literal("\"ansi\""),
            "eawf-hook status line",
            S1Batch6,
        ),
        UL_ENV,
    ),
    with_layers(
        personal(
            "statusline.glyphs",
            StatuslineConsole,
            Choice(&["nerd", "unicode", "ascii"]),
            Literal("\"nerd\""),
            "eawf-hook status line",
            S1Batch6,
        ),
        UL_ENV,
    ),
    personal(
        "statusline.ink",
        StatuslineConsole,
        Choice(&["auto", "30", "97"]),
        Literal("\"auto\""),
        "eawf-hook status line",
        S1Batch6,
    ),
    personal(
        "statusline.bar_width",
        StatuslineConsole,
        range(10, 40),
        Literal("20"),
        "eawf-hook status line",
        S1Batch6,
    ),
    personal(
        "statusline.weekly_split",
        StatuslineConsole,
        Choice(&["auto", "off"]),
        Literal("\"auto\""),
        "eawf-hook weekly bar",
        S3Batch6,
    ),
    personal(
        "statusline.limit_scale",
        StatuslineConsole,
        ValueType::LimitScales,
        Literal("{ Fable = 0.5 }"),
        "eawf-hook weekly bar",
        S3Batch6,
    ),
    personal(
        "statusline.ctx_segments",
        StatuslineConsole,
        Bool,
        Literal("true"),
        "eawf-hook context bar",
        S3Batch6,
    ),
    personal(
        "console.theme",
        StatuslineConsole,
        Choice(&["dark", "light", "cb", "auto"]),
        Literal("\"dark\""),
        "eawf-ui console palette",
        S3Batch4,
    ),
    personal(
        "console.glyphs",
        StatuslineConsole,
        Choice(&["auto", "ascii", "unicode"]),
        Literal("\"auto\""),
        "eawf-ui console glyph set",
        S3Batch4,
    ),
    // Telemetry and reflect.
    user(
        "telemetry.enabled",
        TelemetryReflect,
        Bool,
        Literal("true"),
        "eawf-hub telemetry recorder",
        S2Batch4a,
    ),
    user(
        "reflect.pricing.overrides",
        TelemetryReflect,
        ValueType::PriceOverrides,
        Unset,
        "eawf-reflect pricing",
        S3Batch3,
    ),
    personal(
        "reflect.headline",
        TelemetryReflect,
        Choice(&["api_equivalent", "tokens"]),
        Literal("\"api_equivalent\""),
        "eawf-reflect report page",
        S3Batch3,
    ),
    user(
        "reflect.pricing.fetch",
        TelemetryReflect,
        Choice(&["on_demand", "never"]),
        Literal("\"on_demand\""),
        "eawf reflect run",
        S3Batch3,
    ),
];
