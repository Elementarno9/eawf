//! The closed serde models of the three configuration files: the user
//! file, the repository file `.ea/config.toml` and the local file
//! `.ea/local/config.toml`. Each file model holds exactly the keys whose
//! layers include that file, every table refuses unknown fields, and every
//! value is checked against its type and range while it is parsed, so a
//! parsed file holds only values the catalogue admits.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt;

use eawf_model::keys::{OperatorKey, ProjectCode};
use eawf_model::urn::UrnTarget;
use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::Deserialize;

/// The upper bound of an integer setting that only has a lower bound.
pub const UNBOUNDED: i64 = i64::MAX;

/// An integer setting value inside `MIN..=MAX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize)]
#[serde(try_from = "i64")]
pub struct Bounded<const MIN: i64, const MAX: i64>(i64);

/// An integer at least 1, the type of every count, budget and limit that
/// has no upper bound.
pub type AtLeastOne = Bounded<1, UNBOUNDED>;

impl<const MIN: i64, const MAX: i64> Bounded<MIN, MAX> {
    /// Returns the value.
    #[must_use]
    pub const fn get(self) -> i64 {
        self.0
    }
}

/// An integer outside the range of its setting.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RangeError {
    /// The value is outside `min..=max`.
    #[error("{value} is outside {min} to {max}")]
    Between {
        /// The refused value.
        value: i64,
        /// The lowest allowed value.
        min: i64,
        /// The highest allowed value.
        max: i64,
    },
    /// The value is below `min`, and the setting has no upper bound.
    #[error("{value} is below the minimum {min}")]
    Below {
        /// The refused value.
        value: i64,
        /// The lowest allowed value.
        min: i64,
    },
}

impl<const MIN: i64, const MAX: i64> TryFrom<i64> for Bounded<MIN, MAX> {
    type Error = RangeError;

    /// Accepts `value` when it lies inside `MIN..=MAX`.
    ///
    /// # Errors
    ///
    /// Returns [`RangeError::Below`] for a setting without an upper bound
    /// and [`RangeError::Between`] otherwise.
    fn try_from(value: i64) -> Result<Self, Self::Error> {
        if (MIN..=MAX).contains(&value) {
            Ok(Self(value))
        } else if MAX == UNBOUNDED {
            Err(RangeError::Below { value, min: MIN })
        } else {
            Err(RangeError::Between {
                value,
                min: MIN,
                max: MAX,
            })
        }
    }
}

impl<const MIN: i64, const MAX: i64> JsonSchema for Bounded<MIN, MAX> {
    fn inline_schema() -> bool {
        true
    }

    fn schema_name() -> Cow<'static, str> {
        Cow::Owned(format!("Bounded_{MIN}_{MAX}"))
    }

    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        if MAX == UNBOUNDED {
            json_schema!({ "type": "integer", "minimum": MIN })
        } else {
            json_schema!({ "type": "integer", "minimum": MIN, "maximum": MAX })
        }
    }
}

/// A string value that does not have the form its setting requires.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{value:?} is not {expected}")]
pub struct FormError {
    /// What the setting requires.
    pub expected: &'static str,
    /// The refused value.
    pub value: String,
}

/// Declares a newtype over a parsed value, accepted only when `$valid`
/// holds, so every checked string setting parses the same way.
macro_rules! checked {
    ($(#[$doc:meta])* $name:ident($inner:ty), $expected:literal, $valid:expr) => {
        // The caller's attributes follow the derive, so a schemars helper
        // attribute among them comes after the derive that introduces it.
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Deserialize, JsonSchema)]
        #[serde(try_from = "String")]
        $(#[$doc])*
        pub struct $name(String);

        impl $name {
            /// Returns the value as written.
            #[must_use]
            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = FormError;

            #[doc = concat!("Accepts `value` when it is ", $expected, ".")]
            ///
            /// # Errors
            ///
            /// Returns a [`FormError`] naming the required form otherwise.
            fn try_from(value: String) -> Result<Self, Self::Error> {
                let valid: fn(&$inner) -> bool = $valid;
                if valid(&value) {
                    Ok(Self(value))
                } else {
                    Err(FormError {
                        expected: $expected,
                        value,
                    })
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

checked!(
    /// `project.name`: at most 72 characters.
    ProjectName(str),
    "a project name of at most 72 characters",
    |s| s.chars().count() <= 72
);
checked!(
    /// A branch name that `git check-ref-format --branch` accepts.
    BranchName(str),
    "a branch name that git check-ref-format --branch accepts",
    is_branch_name
);
checked!(
    /// An absolute directory path, or one that starts with `~/`.
    DirectoryPath(str),
    "an absolute directory path or one that starts with ~/",
    |s| s.starts_with("~/") || std::path::Path::new(s).is_absolute()
);
checked!(
    /// A host name or a `*.<domain>` pattern, without scheme or port.
    HostPattern(str),
    "a host name or a *.<domain> pattern without scheme or port",
    is_host_pattern
);
/// The rule profiles this release builds in: `core` and the two packs
/// outside it. `rules.profiles` admits no other id.
pub const BUILT_IN_PROFILES: [&str; 3] = ["core", "python", "plotting"];

checked!(
    /// A rule profile id; the profiles that exist are those `eawf-rules`
    /// builds in.
    #[schemars(extend("enum" = BUILT_IN_PROFILES))]
    ProfileId(str),
    "a built-in profile id: core, python or plotting",
    |s| BUILT_IN_PROFILES.contains(&s)
);
checked!(
    /// A route selector in one of the six forms: `<activity>/<role>@<size>`,
    /// `<activity>@<size>`, `<activity>/<role>`, `<activity>`, `*/<role>` or
    /// `default`.
    Selector(str),
    "a route selector of the form <activity>[/<role>][@<size>], */<role> or default",
    is_selector
);
checked!(
    /// A `YYYY-MM-DD` date written as a string, because the TOML subset
    /// refuses date values.
    DateString(str),
    "a YYYY-MM-DD date string",
    is_date_string
);

/// `schema_version` of the repository file: `"<N>.0"`, where N is the
/// store format of the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(try_from = "String")]
pub struct StoreFormatVersion(u32);

impl StoreFormatVersion {
    /// Returns N of `"<N>.0"`, the store format the repository file
    /// declares.
    #[must_use]
    pub const fn format(self) -> u32 {
        self.0
    }
}

impl TryFrom<String> for StoreFormatVersion {
    type Error = FormError;

    /// Accepts `"<N>.0"` with N a positive number without leading zeros.
    ///
    /// # Errors
    ///
    /// Returns a [`FormError`] for any other string.
    fn try_from(value: String) -> Result<Self, Self::Error> {
        value
            .strip_suffix(".0")
            .filter(|n| !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|n| n.parse().ok())
            .map(Self)
            .ok_or(FormError {
                expected: "a store format version of the form \"<N>.0\"",
                value,
            })
    }
}

/// `schema_version` of the user and local files, which carry the literal
/// `"2.0"` and no store format.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
pub enum FixedSchemaVersion {
    /// `"2.0"`.
    #[serde(rename = "2.0")]
    V2,
}

/// The activities a route selector may name.
const ACTIVITIES: [&str; 11] = [
    "research",
    "plan",
    "design",
    "implement",
    "test",
    "review",
    "integrate",
    "commit",
    "release",
    "deploy",
    "operate",
];
/// The roles a route selector or a tool list may name.
const ROLES: [&str; 6] = [
    "executor",
    "researcher",
    "reviewer",
    "auditor",
    "planner",
    "memory",
];
/// The Task effort buckets a route selector may name.
const SIZES: [&str; 5] = ["XS", "S", "M", "L", "XL"];

fn is_selector(s: &str) -> bool {
    if s == "default" {
        return true;
    }
    if let Some(role) = s.strip_prefix("*/") {
        return ROLES.contains(&role);
    }
    let (head, size_ok) = match s.split_once('@') {
        Some((head, size)) => (head, SIZES.contains(&size)),
        None => (s, true),
    };
    let target_ok = match head.split_once('/') {
        Some((activity, role)) => ACTIVITIES.contains(&activity) && ROLES.contains(&role),
        None => ACTIVITIES.contains(&head),
    };
    size_ok && target_ok
}

fn is_branch_name(s: &str) -> bool {
    let forbidden_byte = |b: u8| b.is_ascii_control() || b" ~^:?*[\\".contains(&b);
    !s.is_empty()
        && s != "@"
        && !s.starts_with('-')
        && !s.ends_with('/')
        && !s.ends_with('.')
        && !s.contains("..")
        && !s.contains("@{")
        && !s.bytes().any(forbidden_byte)
        && s.split('/')
            .all(|part| !part.is_empty() && !part.starts_with('.') && !part.ends_with(".lock"))
}

fn is_host_pattern(s: &str) -> bool {
    let host = s.strip_prefix("*.").unwrap_or(s);
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    };
    host.len() <= 253 && host.split('.').all(label_ok)
}

fn is_date_string(s: &str) -> bool {
    let bytes = s.as_bytes();
    let digits = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && digits(0..4)
        && digits(5..7)
        && digits(8..10)
        && matches!(s[5..7].parse::<u8>(), Ok(1..=12))
        && matches!(s[8..10].parse::<u8>(), Ok(1..=31))
}

/// A model id list that holds at least one id.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(try_from = "Vec<String>")]
pub struct ModelIds(Vec<String>);

impl ModelIds {
    /// Returns the model ids in file order.
    #[must_use]
    pub fn ids(&self) -> &[String] {
        &self.0
    }
}

impl TryFrom<Vec<String>> for ModelIds {
    type Error = FormError;

    /// Accepts a non-empty list.
    ///
    /// # Errors
    ///
    /// Returns a [`FormError`] for an empty list.
    fn try_from(ids: Vec<String>) -> Result<Self, Self::Error> {
        if ids.is_empty() {
            Err(FormError {
                expected: "a non-empty list of model ids",
                value: "[]".to_owned(),
            })
        } else {
            Ok(Self(ids))
        }
    }
}

/// A usage-report limit scale: a number above 0 and at most 1.
#[derive(Debug, Clone, Copy, PartialEq, PartialOrd, Deserialize, JsonSchema)]
#[serde(try_from = "f64")]
pub struct LimitScale(f64);

impl LimitScale {
    /// Returns the factor.
    #[must_use]
    pub const fn get(self) -> f64 {
        self.0
    }
}

impl TryFrom<f64> for LimitScale {
    type Error = FormError;

    /// Accepts a factor above 0 and at most 1.
    ///
    /// # Errors
    ///
    /// Returns a [`FormError`] for any other number.
    fn try_from(value: f64) -> Result<Self, Self::Error> {
        if value > 0.0 && value <= 1.0 {
            Ok(Self(value))
        } else {
            Err(FormError {
                expected: "a number above 0 and at most 1",
                value: value.to_string(),
            })
        }
    }
}

/// A worker provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    /// Claude.
    Claude,
    /// Codex.
    Codex,
}

/// `ask` or `auto`: `approvals.ship_open`, `rules.review.apply_idle` and
/// `memory.approve.*`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AskOrAuto {
    /// Ask the operator.
    Ask,
    /// Proceed without asking.
    Auto,
}

/// `approvals.plan`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PlanApproval {
    /// Ask for every plan.
    Ask,
    /// Approve a patch plan within `approvals.plan_auto_max_eu`.
    AutoPatch,
}

/// `approvals.accept`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcceptApproval {
    /// Ask before acceptance.
    Ask,
    /// Accept once CI is green.
    AutoWhenGreen,
}

/// `approvals.prerelease`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PrereleaseApproval {
    /// Ask a separate question.
    Ask,
    /// Release with the acceptance answer.
    WithAccept,
    /// Release without asking.
    Auto,
}

/// `approvals.forks`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ForksApproval {
    /// Wait for the answer.
    Ask,
    /// Take the recommended option when the window closes.
    RecommendedAfter,
}

/// `approvals.budget_overrun`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BudgetOverrun {
    /// Ask the operator.
    Ask,
    /// Stop dispatch without a question.
    Pause,
}

/// `questions.delivery`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QuestionDelivery {
    /// The host session only.
    Session,
    /// The console only.
    Console,
    /// Both surfaces.
    Both,
}

/// `questions.page.publish`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PagePublish {
    /// Never publish the question page.
    Never,
    /// Publish it with the host's own publishing tool.
    Host,
}

/// `dispatch.driver`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DispatchDriver {
    /// The hub drives the Batch loop.
    Hub,
    /// The operator's session drives it.
    Session,
}

/// `providers.claude.driver`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeDriver {
    /// The Agent SDK worker.
    Sdk,
    /// The unmodified Claude Code program as `claude -p`.
    Cli,
}

/// `accounts.claude.auth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeAuth {
    /// The plan login.
    Subscription,
    /// An API key.
    ApiKey,
    /// No Claude workers.
    None,
}

/// `accounts.codex.auth`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CodexAuth {
    /// The `codex login` login.
    Subscription,
    /// An API key.
    ApiKey,
}

/// `jail.profile`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JailProfile {
    /// The strictest profile.
    Strict,
    /// The default profile.
    Standard,
    /// The loosest profile.
    Trusting,
}

/// A typed launch failure that `routing.fallback` reroutes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FallbackCause {
    /// The login is rate limited.
    RateLimited,
    /// The provider is unavailable.
    Unavailable,
    /// The login lacks the entitlement.
    Entitlement,
}

/// A scope of memory notes a worker receives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    /// The operator's own notes.
    User,
    /// The workspace's notes.
    Workspace,
    /// The project's notes.
    Project,
    /// The Track's notes.
    Track,
    /// The role's notes.
    Role,
}

/// `vcs.accept_via`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AcceptVia {
    /// Fast-forward the integration branch to the reviewed head.
    Push,
    /// Call the hosting service's merge.
    HostMerge,
    /// Accept when the seal file reaches the integration branch.
    Observe,
}

/// `vcs.merge_method`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum MergeMethod {
    /// Squash merge.
    Squash,
    /// Rebase merge.
    Rebase,
    /// Merge commit.
    Merge,
}

/// `vcs.host`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VcsHost {
    /// GitHub.
    Github,
    /// No hosting service.
    None,
}

/// One entry of `release.targets`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseTarget {
    /// A GitHub Release.
    Github,
    /// The npm packages.
    Npm,
    /// Only the tag; the repository's own workflow releases.
    Tag,
}

/// `vcs.coauthor.mode`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CoauthorMode {
    /// The runtime's co-author trailer.
    Runtime,
    /// No co-author trailer.
    Disabled,
}

/// `statusline.theme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
pub enum StatuslineTheme {
    /// The terminal's ANSI colours.
    Ansi,
    /// Catppuccin Latte.
    CatppuccinLatte,
    /// Catppuccin Frappe.
    CatppuccinFrappe,
    /// Catppuccin Macchiato.
    CatppuccinMacchiato,
    /// Catppuccin Mocha.
    CatppuccinMocha,
    /// No colour.
    None,
}

/// `statusline.glyphs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum StatuslineGlyphs {
    /// Nerd Font glyphs.
    Nerd,
    /// Plain Unicode glyphs.
    Unicode,
    /// ASCII only.
    Ascii,
}

/// `statusline.ink`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
pub enum StatuslineInk {
    /// Chosen from the theme.
    #[serde(rename = "auto")]
    Auto,
    /// ANSI colour 30.
    #[serde(rename = "30")]
    Dark,
    /// ANSI colour 97.
    #[serde(rename = "97")]
    Light,
}

/// `statusline.weekly_split`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WeeklySplit {
    /// Drawn when the data is fresh.
    Auto,
    /// Never drawn.
    Off,
}

/// `console.theme`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConsoleTheme {
    /// Dark palette.
    Dark,
    /// Light palette.
    Light,
    /// Colour-blind palette.
    Cb,
    /// Chosen from the terminal.
    Auto,
}

/// `console.glyphs`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConsoleGlyphs {
    /// Chosen from the terminal.
    Auto,
    /// ASCII only.
    Ascii,
    /// Unicode glyphs.
    Unicode,
}

/// `reflect.headline`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReflectHeadline {
    /// The API-equivalent cost.
    ApiEquivalent,
    /// Token counts.
    Tokens,
}

/// `reflect.pricing.fetch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PricingFetch {
    /// Fetch prices when a report needs them.
    OnDemand,
    /// Never fetch.
    Never,
}

/// The user file, `config.toml` in the instance's user configuration
/// folder: every key but `project.*`, plus `projects.<CODE>` tables of
/// guarded keys.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UserFile {
    /// `schema_version`.
    pub schema_version: FixedSchemaVersion,
    /// `hub.*`.
    pub hub: Option<Hub>,
    /// `operator.*`.
    pub operator: Option<Operator>,
    /// `budget.*`.
    pub budget: Option<Budget>,
    /// `approvals.*`.
    pub approvals: Option<Approvals>,
    /// `questions.*`.
    pub questions: Option<UserQuestions>,
    /// `dispatch.*`.
    pub dispatch: Option<Dispatch>,
    /// `routing.*`.
    pub routing: Option<Routing>,
    /// `providers.*`.
    pub providers: Option<Providers>,
    /// `accounts.*`.
    pub accounts: Option<Accounts>,
    /// `agents.*`.
    pub agents: Option<Agents>,
    /// `research.*`.
    pub research: Option<Research>,
    /// `jail.*`.
    pub jail: Option<Jail>,
    /// `network.*`.
    pub network: Option<Network>,
    /// `local.*`.
    pub local: Option<LocalPaths>,
    /// `rules.*`.
    pub rules: Option<Rules>,
    /// `memory.*`.
    pub memory: Option<UserMemory>,
    /// `vcs.*`.
    pub vcs: Option<Vcs>,
    /// `release.*`.
    pub release: Option<Release>,
    /// `statusline.*`.
    pub statusline: Option<Statusline>,
    /// `console.*`.
    pub console: Option<Console>,
    /// `telemetry.*`.
    pub telemetry: Option<Telemetry>,
    /// `reflect.*`.
    pub reflect: Option<UserReflect>,
    /// `projects.<CODE>`: guarded keys that loosen the ceiling for one
    /// repository on this machine.
    pub projects: Option<HashMap<ProjectCode, ProjectOverrides>>,
}

/// The repository file `.ea/config.toml`: repository and guarded keys.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RepositoryFile {
    /// `schema_version`.
    pub schema_version: StoreFormatVersion,
    /// `project.*`.
    pub project: Project,
    /// `approvals.*`.
    pub approvals: Option<Approvals>,
    /// `dispatch.*`.
    pub dispatch: Option<Dispatch>,
    /// `routing.*`.
    pub routing: Option<Routing>,
    /// `agents.*`.
    pub agents: Option<Agents>,
    /// `research.*`.
    pub research: Option<Research>,
    /// `jail.*`.
    pub jail: Option<Jail>,
    /// `network.*`.
    pub network: Option<Network>,
    /// `rules.*`.
    pub rules: Option<Rules>,
    /// `memory.*`.
    pub memory: Option<Memory>,
    /// `vcs.*`.
    pub vcs: Option<Vcs>,
    /// `release.*`.
    pub release: Option<Release>,
}

impl RepositoryFile {
    /// Returns the repository target that `project.code` names, the scope
    /// every URN of this repository is minted under.
    #[must_use]
    pub fn urn_scope(&self) -> UrnTarget {
        UrnTarget::Repository(self.project.code.clone())
    }
}

/// The local file `.ea/local/config.toml`: repository, personal and
/// guarded keys.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocalFile {
    /// `schema_version`.
    pub schema_version: FixedSchemaVersion,
    /// `approvals.*`.
    pub approvals: Option<Approvals>,
    /// `questions.*`.
    pub questions: Option<PersonalQuestions>,
    /// `dispatch.*`.
    pub dispatch: Option<Dispatch>,
    /// `routing.*`.
    pub routing: Option<Routing>,
    /// `agents.*`.
    pub agents: Option<Agents>,
    /// `research.*`.
    pub research: Option<Research>,
    /// `jail.*`.
    pub jail: Option<Jail>,
    /// `network.*`.
    pub network: Option<Network>,
    /// `rules.*`.
    pub rules: Option<Rules>,
    /// `memory.*`.
    pub memory: Option<Memory>,
    /// `vcs.*`.
    pub vcs: Option<Vcs>,
    /// `release.*`.
    pub release: Option<Release>,
    /// `statusline.*`.
    pub statusline: Option<Statusline>,
    /// `console.*`.
    pub console: Option<Console>,
    /// `reflect.*`.
    pub reflect: Option<PersonalReflect>,
}

/// A `projects.<CODE>` table of the user file: guarded keys only.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProjectOverrides {
    /// `approvals.*`.
    pub approvals: Option<Approvals>,
    /// `dispatch.helper_*`.
    pub dispatch: Option<HelperLimits>,
    /// `agents.*`.
    pub agents: Option<Agents>,
    /// `research.*`.
    pub research: Option<Research>,
    /// `jail.*`.
    pub jail: Option<Jail>,
    /// `network.*`.
    pub network: Option<Network>,
    /// `rules.review.apply_idle`.
    pub rules: Option<GuardedRules>,
    /// `memory.approve.*` and `memory.consolidate.*`.
    pub memory: Option<GuardedMemory>,
}

/// `hub.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Hub {
    /// `hub.max_runs`.
    pub max_runs: Option<AtLeastOne>,
    /// `hub.auto_certify`.
    pub auto_certify: Option<bool>,
}

/// `operator.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Operator {
    /// `operator.principal`.
    pub principal: Option<OperatorKey>,
}

/// `budget.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Budget {
    /// `budget.inflight_tokens`.
    pub inflight_tokens: Option<AtLeastOne>,
}

/// `project.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Project {
    /// `project.code`, required.
    pub code: ProjectCode,
    /// `project.name`.
    pub name: Option<ProjectName>,
}

/// `approvals.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Approvals {
    /// `approvals.plan`.
    pub plan: Option<PlanApproval>,
    /// `approvals.plan_auto_max_eu`.
    pub plan_auto_max_eu: Option<Bounded<1, 40>>,
    /// `approvals.ship_open`.
    pub ship_open: Option<AskOrAuto>,
    /// `approvals.accept`.
    pub accept: Option<AcceptApproval>,
    /// `approvals.prerelease`.
    pub prerelease: Option<PrereleaseApproval>,
    /// `approvals.forks`.
    pub forks: Option<ForksApproval>,
    /// `approvals.forks_window_minutes`.
    pub forks_window_minutes: Option<Bounded<5, 1440>>,
    /// `approvals.fix_loop.*`.
    pub fix_loop: Option<FixLoop>,
    /// `approvals.budget_overrun`.
    pub budget_overrun: Option<BudgetOverrun>,
}

/// `approvals.fix_loop.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FixLoop {
    /// `approvals.fix_loop.max_rounds`.
    pub max_rounds: Option<Bounded<1, 6>>,
    /// `approvals.fix_loop.effort_percent`.
    pub effort_percent: Option<Bounded<0, 100>>,
}

/// `questions.*` of the user file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UserQuestions {
    /// `questions.bulk.*`.
    pub bulk: Option<QuestionsBulk>,
    /// `questions.delivery`.
    pub delivery: Option<QuestionDelivery>,
    /// `questions.page.*`.
    pub page: Option<QuestionsPage>,
}

/// `questions.*` of the local file: the personal keys.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PersonalQuestions {
    /// `questions.bulk.*`.
    pub bulk: Option<QuestionsBulk>,
    /// `questions.delivery`.
    pub delivery: Option<QuestionDelivery>,
}

/// `questions.bulk.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionsBulk {
    /// `questions.bulk.accept_recommended`.
    pub accept_recommended: Option<bool>,
}

/// `questions.page.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct QuestionsPage {
    /// `questions.page.publish`.
    pub publish: Option<PagePublish>,
}

/// `dispatch.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Dispatch {
    /// `dispatch.driver`.
    pub driver: Option<DispatchDriver>,
    /// `dispatch.helper_max_turns`.
    pub helper_max_turns: Option<AtLeastOne>,
    /// `dispatch.helper_max_tokens`.
    pub helper_max_tokens: Option<AtLeastOne>,
}

/// `dispatch.helper_*` of a `projects.<CODE>` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct HelperLimits {
    /// `dispatch.helper_max_turns`.
    pub helper_max_turns: Option<AtLeastOne>,
    /// `dispatch.helper_max_tokens`.
    pub helper_max_tokens: Option<AtLeastOne>,
}

/// `routing.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Routing {
    /// `routing.routes`: selector to one route or a list of routes.
    pub routes: Option<BTreeMap<Selector, RouteChoice>>,
    /// `routing.fallback`.
    pub fallback: Option<Fallback>,
}

/// The value of one route selector.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum RouteChoice {
    /// One route.
    One(Route),
    /// Several routes; the hub runs each and requires all to pass.
    List(Vec<Route>),
}

/// One route.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Route {
    /// The provider.
    pub provider: Provider,
    /// The model id, bounded by `providers.<p>.models`.
    pub model: String,
    /// The reasoning effort.
    pub effort: String,
    /// The turn limit; unset means none.
    pub max_turns: Option<AtLeastOne>,
}

/// `routing.fallback`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Fallback {
    /// The launch failures that reroute.
    pub on: Option<Vec<FallbackCause>>,
    /// The providers to reroute to, in order.
    pub to: Option<Vec<Provider>>,
}

/// `providers.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Providers {
    /// `providers.claude.*`.
    pub claude: Option<ClaudeProvider>,
    /// `providers.codex.*`.
    pub codex: Option<CodexProvider>,
}

/// `providers.claude.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClaudeProvider {
    /// `providers.claude.models`.
    pub models: Option<ModelIds>,
    /// `providers.claude.stall_seconds`.
    pub stall_seconds: Option<Bounded<60, UNBOUNDED>>,
    /// `providers.claude.wall_seconds`.
    pub wall_seconds: Option<Bounded<300, UNBOUNDED>>,
    /// `providers.claude.permission_wait_seconds`.
    pub permission_wait_seconds: Option<Bounded<1, 120>>,
    /// `providers.claude.driver`.
    pub driver: Option<ClaudeDriver>,
}

/// `providers.codex.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodexProvider {
    /// `providers.codex.models`.
    pub models: Option<ModelIds>,
    /// `providers.codex.stall_seconds`.
    pub stall_seconds: Option<Bounded<60, UNBOUNDED>>,
    /// `providers.codex.wall_seconds`.
    pub wall_seconds: Option<Bounded<300, UNBOUNDED>>,
}

/// `accounts.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Accounts {
    /// `accounts.claude.*`.
    pub claude: Option<ClaudeAccount>,
    /// `accounts.codex.*`.
    pub codex: Option<CodexAccount>,
}

/// `accounts.claude.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClaudeAccount {
    /// `accounts.claude.auth`.
    pub auth: Option<ClaudeAuth>,
}

/// `accounts.codex.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CodexAccount {
    /// `accounts.codex.auth`.
    pub auth: Option<CodexAuth>,
}

/// `agents.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Agents {
    /// `agents.extra_tools`.
    pub extra_tools: Option<ExtraTools>,
}

/// `agents.extra_tools`: tool names appended per role, or for every role
/// under `*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ExtraTools {
    /// `*`: every role.
    #[serde(rename = "*")]
    pub every_role: Option<Vec<String>>,
    /// `executor`.
    pub executor: Option<Vec<String>>,
    /// `researcher`.
    pub researcher: Option<Vec<String>>,
    /// `reviewer`.
    pub reviewer: Option<Vec<String>>,
    /// `auditor`.
    pub auditor: Option<Vec<String>>,
    /// `planner`.
    pub planner: Option<Vec<String>>,
    /// `memory`.
    pub memory: Option<Vec<String>>,
}

/// `research.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Research {
    /// `research.default_rounds`.
    pub default_rounds: Option<Bounded<1, 6>>,
    /// `research.reviewers`.
    pub reviewers: Option<Bounded<1, 4>>,
    /// `research.agent_count`.
    pub agent_count: Option<Bounded<1, 16>>,
}

/// `jail.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Jail {
    /// `jail.profile`.
    pub profile: Option<JailProfile>,
}

/// `network.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Network {
    /// `network.allow.*`.
    pub allow: Option<NetworkAllow>,
}

/// `network.allow.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NetworkAllow {
    /// `network.allow.run`.
    pub run: Option<Vec<HostPattern>>,
    /// `network.allow.gate`.
    pub gate: Option<Vec<HostPattern>>,
}

/// `local.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LocalPaths {
    /// `local.scratch_root`.
    pub scratch_root: Option<DirectoryPath>,
}

/// `rules.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    /// `rules.profiles`.
    pub profiles: Option<Vec<ProfileId>>,
    /// `rules.budget.*`.
    pub budget: Option<RulesBudget>,
    /// `rules.review.*`.
    pub review: Option<RulesReview>,
}

/// `rules.budget.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RulesBudget {
    /// `rules.budget.always_bytes`.
    pub always_bytes: Option<AtLeastOne>,
    /// `rules.budget.pack_bytes`.
    pub pack_bytes: Option<AtLeastOne>,
    /// `rules.budget.trigger_bytes`.
    pub trigger_bytes: Option<AtLeastOne>,
    /// `rules.budget.delta_bytes`.
    pub delta_bytes: Option<AtLeastOne>,
    /// `rules.budget.run_bytes`.
    pub run_bytes: Option<AtLeastOne>,
}

/// `rules.review.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RulesReview {
    /// `rules.review.every_days`.
    pub every_days: Option<AtLeastOne>,
    /// `rules.review.apply_idle`.
    pub apply_idle: Option<AskOrAuto>,
}

/// `rules.*` of a `projects.<CODE>` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardedRules {
    /// `rules.review.*`.
    pub review: Option<GuardedRulesReview>,
}

/// `rules.review.*` of a `projects.<CODE>` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardedRulesReview {
    /// `rules.review.apply_idle`.
    pub apply_idle: Option<AskOrAuto>,
}

/// `memory.*` of the repository and local files.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Memory {
    /// `memory.budget.*`.
    pub budget: Option<MemoryBudget>,
    /// `memory.approve.*`.
    pub approve: Option<MemoryApprove>,
    /// `memory.runs.*`.
    pub runs: Option<MemoryRuns>,
    /// `memory.consolidate.*`.
    pub consolidate: Option<MemoryConsolidate>,
}

/// `memory.*` of the user file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UserMemory {
    /// `memory.budget.*`.
    pub budget: Option<MemoryBudget>,
    /// `memory.approve.*`.
    pub approve: Option<MemoryApprove>,
    /// `memory.runs.*`.
    pub runs: Option<MemoryRuns>,
    /// `memory.consolidate.*`.
    pub consolidate: Option<MemoryConsolidate>,
    /// `memory.providers`.
    pub providers: Option<Vec<Provider>>,
    /// `memory.mirror.*`.
    pub mirror: Option<MemoryMirror>,
}

/// `memory.*` of a `projects.<CODE>` table.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GuardedMemory {
    /// `memory.approve.*`.
    pub approve: Option<MemoryApprove>,
    /// `memory.consolidate.*`.
    pub consolidate: Option<MemoryConsolidate>,
}

/// `memory.budget.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryBudget {
    /// `memory.budget.index_bytes`.
    pub index_bytes: Option<AtLeastOne>,
    /// `memory.budget.body_bytes`.
    pub body_bytes: Option<AtLeastOne>,
}

/// `memory.approve.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryApprove {
    /// `memory.approve.project`.
    pub project: Option<AskOrAuto>,
    /// `memory.approve.behaviour`.
    pub behaviour: Option<AskOrAuto>,
    /// `memory.approve.retire`.
    pub retire: Option<AskOrAuto>,
    /// `memory.approve.widen`.
    pub widen: Option<AskOrAuto>,
}

/// `memory.runs.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryRuns {
    /// `memory.runs.scopes`.
    pub scopes: Option<Vec<MemoryScope>>,
}

/// `memory.consolidate.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryConsolidate {
    /// `memory.consolidate.max_tokens`.
    pub max_tokens: Option<AtLeastOne>,
}

/// `memory.mirror.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MemoryMirror {
    /// `memory.mirror.hosts`.
    pub hosts: Option<Vec<Provider>>,
}

/// `vcs.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Vcs {
    /// `vcs.integration_branch`.
    pub integration_branch: Option<BranchName>,
    /// `vcs.release_branch`.
    pub release_branch: Option<BranchName>,
    /// `vcs.accept_via`.
    pub accept_via: Option<AcceptVia>,
    /// `vcs.merge_method`.
    pub merge_method: Option<MergeMethod>,
    /// `vcs.host`.
    pub host: Option<VcsHost>,
    /// `vcs.coauthor.*`.
    pub coauthor: Option<Coauthor>,
}

/// `vcs.coauthor.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Coauthor {
    /// `vcs.coauthor.mode`.
    pub mode: Option<CoauthorMode>,
    /// `vcs.coauthor.require_trailer`.
    pub require_trailer: Option<bool>,
}

/// `release.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Release {
    /// `release.targets`.
    pub targets: Option<Vec<ReleaseTarget>>,
}

/// `statusline.*`.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Statusline {
    /// `statusline.theme`.
    pub theme: Option<StatuslineTheme>,
    /// `statusline.glyphs`.
    pub glyphs: Option<StatuslineGlyphs>,
    /// `statusline.ink`.
    pub ink: Option<StatuslineInk>,
    /// `statusline.bar_width`.
    pub bar_width: Option<Bounded<10, 40>>,
    /// `statusline.weekly_split`.
    pub weekly_split: Option<WeeklySplit>,
    /// `statusline.limit_scale`: usage-report limit label to its scale.
    pub limit_scale: Option<BTreeMap<String, LimitScale>>,
    /// `statusline.ctx_segments`.
    pub ctx_segments: Option<bool>,
}

/// `console.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Console {
    /// `console.theme`.
    pub theme: Option<ConsoleTheme>,
    /// `console.glyphs`.
    pub glyphs: Option<ConsoleGlyphs>,
}

/// `telemetry.*`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Telemetry {
    /// `telemetry.enabled`.
    pub enabled: Option<bool>,
}

/// `reflect.*` of the user file.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UserReflect {
    /// `reflect.pricing.*`.
    pub pricing: Option<Pricing>,
    /// `reflect.headline`.
    pub headline: Option<ReflectHeadline>,
}

/// `reflect.*` of the local file: the personal key.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PersonalReflect {
    /// `reflect.headline`.
    pub headline: Option<ReflectHeadline>,
}

/// `reflect.pricing.*`.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Pricing {
    /// `reflect.pricing.overrides`: model id to its override.
    pub overrides: Option<BTreeMap<String, PriceOverride>>,
    /// `reflect.pricing.fetch`.
    pub fetch: Option<PricingFetch>,
}

/// One entry of `reflect.pricing.overrides`.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PriceOverride {
    /// The rates, in USD per million tokens.
    pub rates: Rates,
    /// The first day the rates apply.
    pub effective_from: DateString,
    /// A free note.
    pub note: String,
}

/// The rate fields of a price file row, in USD per million tokens.
#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Rates {
    /// Input tokens.
    pub input: f64,
    /// Output tokens.
    pub output: f64,
    /// Cache reads.
    pub cache_read: f64,
    /// Cache writes per write class, such as `5m` or `1h`.
    pub cache_write: BTreeMap<String, f64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_admits_its_edges_and_refuses_one_past_them() {
        assert_eq!(Bounded::<1, 40>::try_from(1).map(Bounded::get), Ok(1));
        assert_eq!(Bounded::<1, 40>::try_from(40).map(Bounded::get), Ok(40));
        assert!(matches!(
            Bounded::<1, 40>::try_from(0),
            Err(RangeError::Between {
                value: 0,
                min: 1,
                max: 40
            })
        ));
        assert!(matches!(
            Bounded::<1, 40>::try_from(41),
            Err(RangeError::Between { value: 41, .. })
        ));
        assert!(matches!(
            AtLeastOne::try_from(0),
            Err(RangeError::Below { value: 0, min: 1 })
        ));
        assert_eq!(
            AtLeastOne::try_from(i64::MAX).map(Bounded::get),
            Ok(i64::MAX)
        );
    }

    #[test]
    fn profile_id_admits_each_built_in_profile_and_names_them_on_refusal() {
        for id in BUILT_IN_PROFILES {
            assert_eq!(
                ProfileId::try_from(id.to_owned()).map(|p| p.as_str().to_owned()),
                Ok(id.to_owned())
            );
        }
        let refused = ProfileId::try_from("agent-driven".to_owned()).err();
        assert_eq!(
            refused.as_ref().map(|error| error.value.as_str()),
            Some("agent-driven")
        );
        let expected = refused.map_or("", |error| error.expected);
        for id in BUILT_IN_PROFILES {
            assert!(expected.contains(id), "{expected}");
        }
    }

    #[test]
    fn store_format_version_reads_n_of_n_dot_zero() {
        let parse = |s: &str| StoreFormatVersion::try_from(s.to_owned()).map(|v| v.format());
        assert_eq!(parse("2.0"), Ok(2));
        assert_eq!(parse("3.0"), Ok(3));
        for refused in [
            "",
            "2",
            "2.1",
            "02.0",
            ".0",
            "x.0",
            "2.0.0",
            "99999999999.0",
        ] {
            assert!(parse(refused).is_err(), "{refused:?} was admitted");
        }
    }

    #[test]
    fn fixed_schema_version_admits_only_two_dot_zero() {
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Probe {
            schema_version: FixedSchemaVersion,
        }
        let parse = |text: &str| toml::from_str::<Probe>(text).map(|p| p.schema_version);
        assert_eq!(
            parse("schema_version = \"2.0\"").ok(),
            Some(FixedSchemaVersion::V2)
        );
        assert!(parse("schema_version = \"3.0\"").is_err());
        assert!(parse("schema_version = 2").is_err());
    }

    #[test]
    fn selector_admits_the_six_forms_only() {
        for admitted in [
            "implement/executor@XS",
            "implement@S",
            "review/auditor",
            "research",
            "*/memory",
            "default",
        ] {
            assert!(
                Selector::try_from(admitted.to_owned()).is_ok(),
                "{admitted:?}"
            );
        }
        for refused in [
            "",
            "Default",
            "implement@XXL",
            "build",
            "review/judge",
            "*/memory@S",
            "*",
            "implement/executor/extra",
            "@S",
        ] {
            assert!(
                Selector::try_from(refused.to_owned()).is_err(),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn branch_name_follows_check_ref_format() {
        for admitted in ["main", "dev", "feature/eawf-v0.1", "a"] {
            assert!(
                BranchName::try_from(admitted.to_owned()).is_ok(),
                "{admitted:?}"
            );
        }
        for refused in [
            "", "@", "-x", "a/", "a.", "a..b", "a@{b", "a b", "a~b", "a^b", "a:b", "a?b", "a*b",
            "a[b", "a\\b", "a//b", ".a", "a/.b", "a.lock",
        ] {
            assert!(
                BranchName::try_from(refused.to_owned()).is_err(),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn host_pattern_refuses_scheme_port_and_bad_labels() {
        for admitted in ["example.com", "*.example.com", "a-b.example.com"] {
            assert!(
                HostPattern::try_from(admitted.to_owned()).is_ok(),
                "{admitted:?}"
            );
        }
        for refused in [
            "",
            "https://example.com",
            "example.com:443",
            "*.",
            "a..b",
            "-a.com",
            "Example.com",
            "*example.com",
            "a.*.com",
        ] {
            assert!(
                HostPattern::try_from(refused.to_owned()).is_err(),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn date_string_admits_yyyy_mm_dd_only() {
        assert!(DateString::try_from("2026-11-10".to_owned()).is_ok());
        for refused in [
            "2026-13-01",
            "2026-00-10",
            "2026-11-00",
            "2026-11-32",
            "2026-1-10",
            "20261110",
            "",
        ] {
            assert!(
                DateString::try_from(refused.to_owned()).is_err(),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn project_name_admits_72_characters_and_refuses_73() {
        assert!(ProjectName::try_from("é".repeat(72)).is_ok());
        assert!(ProjectName::try_from("a".repeat(73)).is_err());
        assert!(ProjectName::try_from(String::new()).is_ok());
    }

    #[test]
    fn model_ids_and_limit_scale_refuse_their_empty_and_out_of_range_values() {
        assert!(ModelIds::try_from(Vec::new()).is_err());
        assert_eq!(
            ModelIds::try_from(vec!["m".to_owned()]).map(|ids| ids.ids().len()),
            Ok(1)
        );
        assert!(LimitScale::try_from(0.0).is_err());
        assert!(LimitScale::try_from(1.000_001).is_err());
        assert!(LimitScale::try_from(1.0).is_ok());
        assert!(LimitScale::try_from(f64::NAN).is_err());
    }

    #[test]
    fn directory_path_admits_absolute_and_home_relative_paths() {
        assert!(DirectoryPath::try_from("~/scratch".to_owned()).is_ok());
        assert!(DirectoryPath::try_from("scratch".to_owned()).is_err());
        assert!(DirectoryPath::try_from("~scratch".to_owned()).is_err());
    }
}
