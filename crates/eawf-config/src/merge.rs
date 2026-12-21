//! Resolving the configuration layers into one effective configuration.
//!
//! Precedence, lowest to highest: built-in, user, the user file's
//! `projects.<CODE>` table for this repository (guarded keys only),
//! repository, local, named environment variable. Maps merge entry by
//! entry, scalars and lists replace, and a route selector's value replaces
//! as a whole. A guarded key resolves by the ratchet instead: the built-in,
//! user and `projects.<CODE>` values set the ceiling, and a repository or
//! local value applies only when it is the same or stricter, so a committed
//! file or an agent's write root can tighten but never loosen. Only the
//! named environment variables override, and never a guarded or user-only
//! key.

use std::collections::BTreeMap;
use std::fmt;

use toml::Value;

use crate::catalogue::{Catalogue, DefaultValue, Guard, Layer, Setting, ValueType};
use crate::load::{Layers, LoadedFile};
use crate::model::{
    AcceptApproval, AcceptVia, Agents, Approvals, AskOrAuto, Bounded, BranchName, BudgetOverrun,
    ClaudeAuth, ClaudeDriver, CoauthorMode, CodexAuth, Console, ConsoleGlyphs, ConsoleTheme,
    DateString, DirectoryPath, Dispatch, DispatchDriver, ExtraTools, Fallback, FallbackCause,
    FixedSchemaVersion, ForksApproval, HostPattern, Jail, JailProfile, LimitScale, LocalFile,
    MemoryApprove, MemoryBudget, MemoryConsolidate, MemoryRuns, MemoryScope, MergeMethod, ModelIds,
    Network, PagePublish, PlanApproval, PrereleaseApproval, PriceOverride, PricingFetch, ProfileId,
    ProjectName, ProjectOverrides, Provider, QuestionDelivery, QuestionsBulk, Rates,
    ReflectHeadline, Release, ReleaseTarget, RepositoryFile, Research, Route, RouteChoice, Routing,
    Rules, Statusline, StatuslineGlyphs, StatuslineInk, StatuslineTheme, StoreFormatVersion,
    UserFile, Vcs, VcsHost, WeeklySplit,
};
use eawf_model::keys::{OperatorKey, ProjectCode};

/// The values a `<p>` segment of a catalogue key stands for.
const PROVIDERS: [&str; 2] = ["claude", "codex"];

/// The effective configuration: every catalogue key, each `<p>` key
/// spelled out per provider, with its value and provenance.
#[derive(Debug, Clone, PartialEq)]
pub struct Effective {
    /// Each key and how it resolved.
    pub settings: BTreeMap<String, Resolved>,
}

/// How one key, or one entry of a map key, resolved.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// The effective value; `None` when no layer sets the key and its
    /// built-in value is unset or derived where it is read.
    pub value: Option<Value>,
    /// The layer whose value won. For a map key it is the highest layer
    /// that sets any entry; [`Resolved::entries`] names the winner of each.
    pub winner: Source,
    /// Every lower value the winner replaced, lowest layer first, each as
    /// its layer wrote it.
    pub overridden: Vec<Setter>,
    /// For a guarded key, the outcome of each repository and local value,
    /// in that order. A repository value held as looser is the
    /// repository's recommendation.
    pub ratchet: Vec<RatchetStep>,
    /// For a map key, how each entry resolved; empty otherwise.
    pub entries: BTreeMap<String, Resolved>,
}

/// One layer's value for a key.
#[derive(Debug, Clone, PartialEq)]
pub struct Setter {
    /// Where the value comes from.
    pub source: Source,
    /// The value as the layer wrote it.
    pub value: Value,
}

/// The layer a value comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// The catalogue's built-in value.
    Builtin,
    /// The user file.
    User(Position),
    /// The user file's `projects.<CODE>` table for this repository.
    Project(Position),
    /// The repository file.
    Repository(Position),
    /// The local file.
    Local(Position),
    /// The named environment variable.
    Env(&'static str),
}

/// Where in a layer file a value was written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Position {
    /// The file label the loader was given.
    pub file: String,
    /// The 1-based line of the key.
    pub line: usize,
}

/// What the ratchet did with one repository or local value of a guarded
/// key.
#[derive(Debug, Clone, PartialEq)]
pub struct RatchetStep {
    /// The value and its layer.
    pub setter: Setter,
    /// Whether it applied.
    pub outcome: RatchetOutcome,
}

/// The outcome of a repository or local value of a guarded key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RatchetOutcome {
    /// The same as or stricter than the value below it: applied.
    Applied,
    /// Looser than the value below it: not applied.
    HeldLooser,
}

/// How the values of a guarded key are ordered from strictest to loosest.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strictness {
    /// The listed values, strictest first.
    Order(&'static [&'static str]),
    /// A lower integer is stricter.
    LowerIsStricter,
    /// A higher integer is stricter.
    HigherIsStricter,
    /// A list holding only values of the other list is stricter.
    Subset,
    /// A role-to-list map is stricter when each role's list holds only
    /// values the other map grants that role, by name or under `*`.
    SubsetPerRole,
}

/// Returns the strictness order of the guarded key `key`.
///
/// `key` is a dotted catalogue key such as `approvals.accept`. Returns
/// `None` for a key that is not guarded; the ratchet then applies a
/// repository or local value only when it equals the value below it.
#[must_use]
pub fn strictness(key: &str) -> Option<Strictness> {
    use Strictness::{HigherIsStricter, LowerIsStricter, Order, Subset, SubsetPerRole};
    const ASK_AUTO: &[&str] = &["ask", "auto"];
    Some(match key {
        "approvals.plan" => Order(&["ask", "auto_patch"]),
        "approvals.ship_open"
        | "rules.review.apply_idle"
        | "memory.approve.project"
        | "memory.approve.behaviour"
        | "memory.approve.retire"
        | "memory.approve.widen" => Order(ASK_AUTO),
        "approvals.accept" => Order(&["ask", "auto_when_green"]),
        "approvals.prerelease" => Order(&["ask", "with_accept", "auto"]),
        "approvals.forks" => Order(&["ask", "recommended_after"]),
        // `pause` stops dispatch without a question, so it is the stricter.
        "approvals.budget_overrun" => Order(&["pause", "ask"]),
        "jail.profile" => Order(&["strict", "standard", "trusting"]),
        "approvals.plan_auto_max_eu"
        | "approvals.fix_loop.max_rounds"
        | "approvals.fix_loop.effort_percent"
        | "research.default_rounds"
        | "research.reviewers"
        | "research.agent_count"
        | "memory.consolidate.max_tokens"
        | "dispatch.helper_max_turns"
        | "dispatch.helper_max_tokens" => LowerIsStricter,
        // A longer window leaves the operator more time to answer first.
        "approvals.forks_window_minutes" => HigherIsStricter,
        "network.allow.run" | "network.allow.gate" => Subset,
        "agents.extra_tools" => SubsetPerRole,
        _ => return None,
    })
}

/// Resolves the loaded layers and the environment into the effective
/// configuration of every key of `catalogue`.
///
/// The `projects.<CODE>` table that applies is the one named by the
/// repository file's `project.code`; without a repository file none does.
/// `env` is the environment to read the named override variables from,
/// injected so the process environment is never read here. A variable
/// whose value names no allowed value of its key is ignored, as is every
/// variable that is not one of `EAWF_STATUSLINE_THEME`,
/// `EAWF_STATUSLINE_GLYPHS`, `NO_COLOR` and `EAWF_COAUTHOR_MODE`.
///
/// Returns every key with its effective value and provenance. Resolution
/// cannot fail: the loader has already refused every invalid file.
#[must_use]
pub fn resolve(
    catalogue: &Catalogue<'_>,
    layers: &Layers,
    env: &BTreeMap<String, String>,
) -> Effective {
    let Layers {
        user: user_file,
        repository: repository_file,
        local: local_file,
    } = layers;
    let mut user = user_file.as_ref().map_or_else(BTreeMap::new, |file| {
        setters(file, "", user_values(&file.model), Source::User)
    });
    let mut project = project_setters(layers);
    let mut repository = repository_file.as_ref().map_or_else(BTreeMap::new, |file| {
        setters(file, "", repository_values(&file.model), Source::Repository)
    });
    let mut local = local_file.as_ref().map_or_else(BTreeMap::new, |file| {
        setters(file, "", local_values(&file.model), Source::Local)
    });
    let mut settings = BTreeMap::new();
    for setting in catalogue.settings {
        for (key, default) in spelled_out(setting) {
            let candidates = Candidates {
                builtin: default.and_then(literal).map(|value| Setter {
                    source: Source::Builtin,
                    value,
                }),
                user: user.remove(&key),
                project: project.remove(&key),
                repository: repository.remove(&key),
                local: local.remove(&key),
                env: env_setter(setting, &key, env),
            };
            let resolved = resolve_key(setting, &key, candidates);
            settings.insert(key, resolved);
        }
    }
    Effective { settings }
}

/// Every layer's value for one key.
struct Candidates {
    builtin: Option<Setter>,
    user: Option<Setter>,
    project: Option<Setter>,
    repository: Option<Setter>,
    local: Option<Setter>,
    env: Option<Setter>,
}

fn resolve_key(setting: &Setting, key: &str, candidates: Candidates) -> Resolved {
    let Candidates {
        builtin,
        user,
        project,
        repository,
        local,
        env,
    } = candidates;
    match setting.guard {
        Guard::Guarded => {
            let mut resolved = Resolved::unset();
            for setter in [builtin, user, project].into_iter().flatten() {
                resolved.replace(setter);
            }
            let strictness = strictness(key);
            for setter in [repository, local].into_iter().flatten() {
                resolved.ratchet(setter, strictness);
            }
            resolved
        }
        Guard::UserOnly => fold(setting, [builtin, user]),
        Guard::No => fold(setting, [builtin, user, repository, local, env]),
    }
}

/// Applies `setters` in precedence order: a map key merges entry by entry,
/// any other key takes the highest value.
fn fold<const N: usize>(setting: &Setting, setters: [Option<Setter>; N]) -> Resolved {
    let mut resolved = Resolved::unset();
    // One level is the full depth for every catalogue map: an entry of
    // `routing.routes` replaces as a whole, and the entries of the other
    // maps are scalars, lists or records whose fields are all required.
    let by_entry = matches!(
        setting.value_type,
        ValueType::Routes
            | ValueType::Fallback
            | ValueType::LimitScales
            | ValueType::PriceOverrides
    );
    for setter in setters.into_iter().flatten() {
        if by_entry && let Value::Table(table) = &setter.value {
            for (name, value) in table {
                resolved
                    .entries
                    .entry(name.clone())
                    .or_insert_with(Resolved::unset)
                    .replace(Setter {
                        source: setter.source.clone(),
                        value: value.clone(),
                    });
            }
        }
        resolved.replace(setter);
    }
    if by_entry && resolved.value.is_some() {
        let merged = resolved
            .entries
            .iter()
            .filter_map(|(name, entry)| Some((name.clone(), entry.value.clone()?)))
            .collect();
        resolved.value = Some(Value::Table(merged));
    }
    resolved
}

impl Resolved {
    const fn unset() -> Self {
        Self {
            value: None,
            winner: Source::Builtin,
            overridden: Vec::new(),
            ratchet: Vec::new(),
            entries: BTreeMap::new(),
        }
    }

    /// Makes `setter` the winner, keeping the value it replaces.
    fn replace(&mut self, setter: Setter) {
        let previous = std::mem::replace(&mut self.winner, setter.source);
        if let Some(value) = self.value.replace(setter.value) {
            self.overridden.push(Setter {
                source: previous,
                value,
            });
        }
    }

    /// Applies `setter` when it is no looser than the current value, and
    /// records the outcome either way.
    fn ratchet(&mut self, setter: Setter, strictness: Option<Strictness>) {
        let applies = self
            .value
            .as_ref()
            .is_some_and(|current| no_looser(strictness, &setter.value, current));
        let outcome = if applies {
            RatchetOutcome::Applied
        } else {
            RatchetOutcome::HeldLooser
        };
        self.ratchet.push(RatchetStep {
            setter: setter.clone(),
            outcome,
        });
        if applies {
            self.replace(setter);
        }
    }
}

/// Whether `candidate` is looser than `current` for the guarded key
/// `key`, by its strictness order; values the order cannot compare count
/// as looser. For a key that is not guarded any change counts as looser.
#[must_use]
pub fn loosens(key: &str, current: &Value, candidate: &Value) -> bool {
    !no_looser(strictness(key), candidate, current)
}

/// Whether `candidate` is the same as or stricter than `current`. Values
/// the order cannot compare, such as a list that is not a subset, count as
/// looser.
fn no_looser(strictness: Option<Strictness>, candidate: &Value, current: &Value) -> bool {
    if candidate == current {
        return true;
    }
    match (strictness, candidate, current) {
        (Some(Strictness::Order(order)), Value::String(candidate), Value::String(current)) => {
            let rank = |value: &str| order.iter().position(|listed| *listed == value);
            matches!((rank(candidate), rank(current)), (Some(c), Some(k)) if c <= k)
        }
        (Some(Strictness::LowerIsStricter), Value::Integer(c), Value::Integer(k)) => c <= k,
        (Some(Strictness::HigherIsStricter), Value::Integer(c), Value::Integer(k)) => c >= k,
        (Some(Strictness::Subset), Value::Array(candidate), Value::Array(current)) => {
            candidate.iter().all(|item| current.contains(item))
        }
        (Some(Strictness::SubsetPerRole), Value::Table(candidate), Value::Table(current)) => {
            let listed = |role: &str| {
                current
                    .get(role)
                    .and_then(Value::as_array)
                    .map_or(&[][..], Vec::as_slice)
            };
            candidate.iter().all(|(role, tools)| {
                let granted = |tool: &Value| {
                    listed(role).contains(tool) || (role != "*" && listed("*").contains(tool))
                };
                tools
                    .as_array()
                    .is_some_and(|tools| tools.iter().all(granted))
            })
        }
        _ => false,
    }
}

/// Returns each key `setting` stands for, `<p>` spelled out per provider,
/// with its built-in literal.
fn spelled_out(setting: &Setting) -> Vec<(String, Option<&'static str>)> {
    let default_for = |provider: &str| match setting.default {
        DefaultValue::Literal(literal) => Some(literal),
        DefaultValue::PerProvider { claude, codex } => {
            if provider == "claude" {
                claude
            } else {
                codex
            }
        }
        DefaultValue::Unset | DefaultValue::Derived(_) => None,
    };
    if setting.key.contains("<p>") {
        PROVIDERS
            .iter()
            .map(|provider| (setting.key.replace("<p>", provider), default_for(provider)))
            .collect()
    } else {
        vec![(setting.key.to_owned(), default_for(""))]
    }
}

/// Parses a catalogue default literal; the catalogue tests hold every
/// literal to TOML.
fn literal(text: &str) -> Option<Value> {
    toml::from_str::<toml::Table>(&format!("v = {text}"))
        .ok()?
        .remove("v")
}

/// Returns the environment override of `key`, when `setting` admits the
/// environment layer and the variable names one of its allowed values.
fn env_setter(setting: &Setting, key: &str, env: &BTreeMap<String, String>) -> Option<Setter> {
    if !setting.layers.contains(&Layer::Env) {
        return None;
    }
    let (variable, value) = match key {
        "statusline.theme" => theme_override(env)?,
        "statusline.glyphs" => (
            "EAWF_STATUSLINE_GLYPHS",
            env.get("EAWF_STATUSLINE_GLYPHS")?.clone(),
        ),
        "vcs.coauthor.mode" => (
            "EAWF_COAUTHOR_MODE",
            env.get("EAWF_COAUTHOR_MODE")?.trim().to_lowercase(),
        ),
        _ => return None,
    };
    let ValueType::Choice(choices) = setting.value_type else {
        return None;
    };
    choices.contains(&value.as_str()).then_some(Setter {
        source: Source::Env(variable),
        value: Value::String(value),
    })
}

/// `NO_COLOR` set to anything non-empty names `none` ahead of
/// `EAWF_STATUSLINE_THEME`, which also takes `dark` and `light` for the
/// Catppuccin Mocha and Latte themes.
fn theme_override(env: &BTreeMap<String, String>) -> Option<(&'static str, String)> {
    if env.get("NO_COLOR").is_some_and(|value| !value.is_empty()) {
        return Some(("NO_COLOR", "none".to_owned()));
    }
    let theme = match env.get("EAWF_STATUSLINE_THEME")?.as_str() {
        "dark" => "catppuccin-mocha",
        "light" => "catppuccin-latte",
        other => other,
    };
    Some(("EAWF_STATUSLINE_THEME", theme.to_owned()))
}

/// Pairs each key a file sets under `prefix` with its value and line.
fn setters<T>(
    file: &LoadedFile<T>,
    prefix: &str,
    values: Flat,
    source: fn(Position) -> Source,
) -> BTreeMap<String, Setter> {
    file.origins
        .iter()
        .filter_map(|origin| {
            let key = origin.key.strip_prefix(prefix)?;
            let value = values.0.get(key)?.clone();
            let position = Position {
                file: file.file.clone(),
                line: origin.line,
            };
            Some((
                key.to_owned(),
                Setter {
                    source: source(position),
                    value,
                },
            ))
        })
        .collect()
}

/// The values of the user file's `projects.<CODE>` table for the
/// repository the repository file names.
fn project_setters(layers: &Layers) -> BTreeMap<String, Setter> {
    let (Some(user), Some(repository)) = (&layers.user, &layers.repository) else {
        return BTreeMap::new();
    };
    let code = &repository.model.project.code;
    user.model
        .projects
        .as_ref()
        .and_then(|projects| projects.get(code))
        .map_or_else(BTreeMap::new, |overrides| {
            setters(
                user,
                &format!("projects.{code}."),
                project_values(overrides),
                Source::Project,
            )
        })
}

/// A file's values by dotted catalogue key.
#[derive(Default)]
struct Flat(BTreeMap<String, Value>);

impl Flat {
    fn put<T: ToValue>(&mut self, key: &str, value: Option<&T>) {
        if let Some(value) = value {
            self.0.insert(key.to_owned(), value.to_value());
        }
    }

    fn approvals(&mut self, approvals: Option<&Approvals>) {
        let Some(a) = approvals else { return };
        self.put("approvals.plan", a.plan.as_ref());
        self.put("approvals.plan_auto_max_eu", a.plan_auto_max_eu.as_ref());
        self.put("approvals.ship_open", a.ship_open.as_ref());
        self.put("approvals.accept", a.accept.as_ref());
        self.put("approvals.prerelease", a.prerelease.as_ref());
        self.put("approvals.forks", a.forks.as_ref());
        self.put(
            "approvals.forks_window_minutes",
            a.forks_window_minutes.as_ref(),
        );
        if let Some(fix_loop) = &a.fix_loop {
            self.put(
                "approvals.fix_loop.max_rounds",
                fix_loop.max_rounds.as_ref(),
            );
            self.put(
                "approvals.fix_loop.effort_percent",
                fix_loop.effort_percent.as_ref(),
            );
        }
        self.put("approvals.budget_overrun", a.budget_overrun.as_ref());
    }

    fn questions_bulk(&mut self, bulk: Option<&QuestionsBulk>) {
        let Some(bulk) = bulk else { return };
        self.put(
            "questions.bulk.accept_recommended",
            bulk.accept_recommended.as_ref(),
        );
    }

    fn dispatch(&mut self, dispatch: Option<&Dispatch>) {
        let Some(d) = dispatch else { return };
        self.put("dispatch.driver", d.driver.as_ref());
        self.put("dispatch.helper_max_turns", d.helper_max_turns.as_ref());
        self.put("dispatch.helper_max_tokens", d.helper_max_tokens.as_ref());
    }

    fn routing(&mut self, routing: Option<&Routing>) {
        let Some(r) = routing else { return };
        self.put("routing.routes", r.routes.as_ref());
        self.put("routing.fallback", r.fallback.as_ref());
    }

    fn agents(&mut self, agents: Option<&Agents>) {
        let Some(a) = agents else { return };
        self.put("agents.extra_tools", a.extra_tools.as_ref());
    }

    fn research(&mut self, research: Option<&Research>) {
        let Some(r) = research else { return };
        self.put("research.default_rounds", r.default_rounds.as_ref());
        self.put("research.reviewers", r.reviewers.as_ref());
        self.put("research.agent_count", r.agent_count.as_ref());
    }

    fn jail(&mut self, jail: Option<&Jail>) {
        let Some(j) = jail else { return };
        self.put("jail.profile", j.profile.as_ref());
    }

    fn network(&mut self, network: Option<&Network>) {
        let Some(allow) = network.and_then(|n| n.allow.as_ref()) else {
            return;
        };
        self.put("network.allow.run", allow.run.as_ref());
        self.put("network.allow.gate", allow.gate.as_ref());
    }

    fn rules(&mut self, rules: Option<&Rules>) {
        let Some(r) = rules else { return };
        self.put("rules.profiles", r.profiles.as_ref());
        if let Some(b) = &r.budget {
            self.put("rules.budget.always_bytes", b.always_bytes.as_ref());
            self.put("rules.budget.pack_bytes", b.pack_bytes.as_ref());
            self.put("rules.budget.trigger_bytes", b.trigger_bytes.as_ref());
            self.put("rules.budget.delta_bytes", b.delta_bytes.as_ref());
            self.put("rules.budget.run_bytes", b.run_bytes.as_ref());
        }
        if let Some(review) = &r.review {
            self.put("rules.review.every_days", review.every_days.as_ref());
            self.put("rules.review.apply_idle", review.apply_idle.as_ref());
        }
    }

    fn memory_budget(&mut self, budget: Option<&MemoryBudget>) {
        let Some(b) = budget else { return };
        self.put("memory.budget.index_bytes", b.index_bytes.as_ref());
        self.put("memory.budget.body_bytes", b.body_bytes.as_ref());
    }

    fn memory_approve(&mut self, approve: Option<&MemoryApprove>) {
        let Some(a) = approve else { return };
        self.put("memory.approve.project", a.project.as_ref());
        self.put("memory.approve.behaviour", a.behaviour.as_ref());
        self.put("memory.approve.retire", a.retire.as_ref());
        self.put("memory.approve.widen", a.widen.as_ref());
    }

    fn memory_runs(&mut self, runs: Option<&MemoryRuns>) {
        let Some(r) = runs else { return };
        self.put("memory.runs.scopes", r.scopes.as_ref());
    }

    fn memory_consolidate(&mut self, consolidate: Option<&MemoryConsolidate>) {
        let Some(c) = consolidate else { return };
        self.put("memory.consolidate.max_tokens", c.max_tokens.as_ref());
    }

    fn vcs(&mut self, vcs: Option<&Vcs>) {
        let Some(v) = vcs else { return };
        self.put("vcs.integration_branch", v.integration_branch.as_ref());
        self.put("vcs.release_branch", v.release_branch.as_ref());
        self.put("vcs.accept_via", v.accept_via.as_ref());
        self.put("vcs.merge_method", v.merge_method.as_ref());
        self.put("vcs.host", v.host.as_ref());
        if let Some(c) = &v.coauthor {
            self.put("vcs.coauthor.mode", c.mode.as_ref());
            self.put("vcs.coauthor.require_trailer", c.require_trailer.as_ref());
        }
    }

    fn release(&mut self, release: Option<&Release>) {
        let Some(r) = release else { return };
        self.put("release.targets", r.targets.as_ref());
    }

    fn statusline(&mut self, statusline: Option<&Statusline>) {
        let Some(s) = statusline else { return };
        self.put("statusline.theme", s.theme.as_ref());
        self.put("statusline.glyphs", s.glyphs.as_ref());
        self.put("statusline.ink", s.ink.as_ref());
        self.put("statusline.bar_width", s.bar_width.as_ref());
        self.put("statusline.weekly_split", s.weekly_split.as_ref());
        self.put("statusline.limit_scale", s.limit_scale.as_ref());
        self.put("statusline.ctx_segments", s.ctx_segments.as_ref());
    }

    fn console(&mut self, console: Option<&Console>) {
        let Some(c) = console else { return };
        self.put("console.theme", c.theme.as_ref());
        self.put("console.glyphs", c.glyphs.as_ref());
    }
}

fn user_values(file: &UserFile) -> Flat {
    let mut flat = Flat::default();
    flat.put("schema_version", Some(&file.schema_version));
    if let Some(hub) = &file.hub {
        flat.put("hub.max_runs", hub.max_runs.as_ref());
        flat.put("hub.auto_certify", hub.auto_certify.as_ref());
    }
    if let Some(operator) = &file.operator {
        flat.put("operator.principal", operator.principal.as_ref());
    }
    if let Some(budget) = &file.budget {
        flat.put("budget.inflight_tokens", budget.inflight_tokens.as_ref());
    }
    flat.approvals(file.approvals.as_ref());
    if let Some(q) = &file.questions {
        flat.questions_bulk(q.bulk.as_ref());
        flat.put("questions.delivery", q.delivery.as_ref());
        if let Some(page) = &q.page {
            flat.put("questions.page.publish", page.publish.as_ref());
        }
    }
    flat.dispatch(file.dispatch.as_ref());
    flat.routing(file.routing.as_ref());
    if let Some(providers) = &file.providers {
        if let Some(c) = &providers.claude {
            flat.put("providers.claude.models", c.models.as_ref());
            flat.put("providers.claude.stall_seconds", c.stall_seconds.as_ref());
            flat.put("providers.claude.wall_seconds", c.wall_seconds.as_ref());
            flat.put(
                "providers.claude.permission_wait_seconds",
                c.permission_wait_seconds.as_ref(),
            );
            flat.put("providers.claude.driver", c.driver.as_ref());
        }
        if let Some(c) = &providers.codex {
            flat.put("providers.codex.models", c.models.as_ref());
            flat.put("providers.codex.stall_seconds", c.stall_seconds.as_ref());
            flat.put("providers.codex.wall_seconds", c.wall_seconds.as_ref());
        }
    }
    if let Some(accounts) = &file.accounts {
        let claude = accounts.claude.as_ref().and_then(|a| a.auth.as_ref());
        flat.put("accounts.claude.auth", claude);
        let codex = accounts.codex.as_ref().and_then(|a| a.auth.as_ref());
        flat.put("accounts.codex.auth", codex);
    }
    flat.agents(file.agents.as_ref());
    flat.research(file.research.as_ref());
    flat.jail(file.jail.as_ref());
    flat.network(file.network.as_ref());
    let UserFile { local: paths, .. } = file;
    if let Some(paths) = paths {
        flat.put("local.scratch_root", paths.scratch_root.as_ref());
    }
    flat.rules(file.rules.as_ref());
    if let Some(m) = &file.memory {
        flat.memory_budget(m.budget.as_ref());
        flat.memory_approve(m.approve.as_ref());
        flat.memory_runs(m.runs.as_ref());
        flat.memory_consolidate(m.consolidate.as_ref());
        flat.put("memory.providers", m.providers.as_ref());
        let hosts = m.mirror.as_ref().and_then(|mirror| mirror.hosts.as_ref());
        flat.put("memory.mirror.hosts", hosts);
    }
    flat.vcs(file.vcs.as_ref());
    flat.release(file.release.as_ref());
    flat.statusline(file.statusline.as_ref());
    flat.console(file.console.as_ref());
    if let Some(telemetry) = &file.telemetry {
        flat.put("telemetry.enabled", telemetry.enabled.as_ref());
    }
    if let Some(reflect) = &file.reflect {
        if let Some(pricing) = &reflect.pricing {
            flat.put("reflect.pricing.overrides", pricing.overrides.as_ref());
            flat.put("reflect.pricing.fetch", pricing.fetch.as_ref());
        }
        flat.put("reflect.headline", reflect.headline.as_ref());
    }
    flat
}

fn project_values(overrides: &ProjectOverrides) -> Flat {
    let mut flat = Flat::default();
    flat.approvals(overrides.approvals.as_ref());
    if let Some(d) = &overrides.dispatch {
        flat.put("dispatch.helper_max_turns", d.helper_max_turns.as_ref());
        flat.put("dispatch.helper_max_tokens", d.helper_max_tokens.as_ref());
    }
    flat.agents(overrides.agents.as_ref());
    flat.research(overrides.research.as_ref());
    flat.jail(overrides.jail.as_ref());
    flat.network(overrides.network.as_ref());
    let apply_idle = overrides
        .rules
        .as_ref()
        .and_then(|rules| rules.review.as_ref())
        .and_then(|review| review.apply_idle.as_ref());
    flat.put("rules.review.apply_idle", apply_idle);
    if let Some(m) = &overrides.memory {
        flat.memory_approve(m.approve.as_ref());
        flat.memory_consolidate(m.consolidate.as_ref());
    }
    flat
}

fn repository_values(file: &RepositoryFile) -> Flat {
    let mut flat = Flat::default();
    flat.put("schema_version", Some(&file.schema_version));
    flat.put("project.code", Some(&file.project.code));
    flat.put("project.name", file.project.name.as_ref());
    flat.approvals(file.approvals.as_ref());
    flat.dispatch(file.dispatch.as_ref());
    flat.routing(file.routing.as_ref());
    flat.agents(file.agents.as_ref());
    flat.research(file.research.as_ref());
    flat.jail(file.jail.as_ref());
    flat.network(file.network.as_ref());
    flat.rules(file.rules.as_ref());
    if let Some(m) = &file.memory {
        flat.memory_budget(m.budget.as_ref());
        flat.memory_approve(m.approve.as_ref());
        flat.memory_runs(m.runs.as_ref());
        flat.memory_consolidate(m.consolidate.as_ref());
    }
    flat.vcs(file.vcs.as_ref());
    flat.release(file.release.as_ref());
    flat
}

fn local_values(file: &LocalFile) -> Flat {
    let mut flat = Flat::default();
    flat.put("schema_version", Some(&file.schema_version));
    flat.approvals(file.approvals.as_ref());
    if let Some(q) = &file.questions {
        flat.questions_bulk(q.bulk.as_ref());
        flat.put("questions.delivery", q.delivery.as_ref());
    }
    flat.dispatch(file.dispatch.as_ref());
    flat.routing(file.routing.as_ref());
    flat.agents(file.agents.as_ref());
    flat.research(file.research.as_ref());
    flat.jail(file.jail.as_ref());
    flat.network(file.network.as_ref());
    flat.rules(file.rules.as_ref());
    if let Some(m) = &file.memory {
        flat.memory_budget(m.budget.as_ref());
        flat.memory_approve(m.approve.as_ref());
        flat.memory_runs(m.runs.as_ref());
        flat.memory_consolidate(m.consolidate.as_ref());
    }
    flat.vcs(file.vcs.as_ref());
    flat.release(file.release.as_ref());
    flat.statusline(file.statusline.as_ref());
    flat.console(file.console.as_ref());
    if let Some(reflect) = &file.reflect {
        flat.put("reflect.headline", reflect.headline.as_ref());
    }
    flat
}

/// A parsed setting value in the form its TOML literal parses to, so a
/// file's value compares with the catalogue's built-in literal.
trait ToValue {
    fn to_value(&self) -> Value;
}

impl ToValue for bool {
    fn to_value(&self) -> Value {
        Value::Boolean(*self)
    }
}

impl ToValue for f64 {
    fn to_value(&self) -> Value {
        Value::Float(*self)
    }
}

impl ToValue for String {
    fn to_value(&self) -> Value {
        Value::String(self.clone())
    }
}

impl<const MIN: i64, const MAX: i64> ToValue for Bounded<MIN, MAX> {
    fn to_value(&self) -> Value {
        Value::Integer(self.get())
    }
}

impl ToValue for LimitScale {
    fn to_value(&self) -> Value {
        Value::Float(self.get())
    }
}

impl ToValue for ModelIds {
    fn to_value(&self) -> Value {
        self.ids().to_vec().to_value()
    }
}

impl ToValue for StoreFormatVersion {
    fn to_value(&self) -> Value {
        Value::String(format!("{}.0", self.format()))
    }
}

impl<T: ToValue> ToValue for Vec<T> {
    fn to_value(&self) -> Value {
        Value::Array(self.iter().map(ToValue::to_value).collect())
    }
}

impl<K: fmt::Display, T: ToValue> ToValue for BTreeMap<K, T> {
    fn to_value(&self) -> Value {
        Value::Table(
            self.iter()
                .map(|(key, value)| (key.to_string(), value.to_value()))
                .collect(),
        )
    }
}

/// Declares the checked string types, which display as written.
macro_rules! as_written {
    ($($ty:ty),+ $(,)?) => {
        $(impl ToValue for $ty {
            fn to_value(&self) -> Value {
                Value::String(self.to_string())
            }
        })+
    };
}

as_written!(
    ProjectName,
    BranchName,
    DirectoryPath,
    HostPattern,
    ProfileId,
    DateString,
    ProjectCode,
    OperatorKey,
);

/// Declares each value enum's spelling in the files.
macro_rules! spelled {
    ($($ty:ident { $($variant:ident => $text:literal),+ $(,)? })+) => {
        $(impl ToValue for $ty {
            fn to_value(&self) -> Value {
                Value::String(match self { $(Self::$variant => $text),+ }.to_owned())
            }
        })+
    };
}

spelled! {
    FixedSchemaVersion { V2 => "2.0" }
    Provider { Claude => "claude", Codex => "codex" }
    AskOrAuto { Ask => "ask", Auto => "auto" }
    PlanApproval { Ask => "ask", AutoPatch => "auto_patch" }
    AcceptApproval { Ask => "ask", AutoWhenGreen => "auto_when_green" }
    PrereleaseApproval { Ask => "ask", WithAccept => "with_accept", Auto => "auto" }
    ForksApproval { Ask => "ask", RecommendedAfter => "recommended_after" }
    BudgetOverrun { Ask => "ask", Pause => "pause" }
    QuestionDelivery { Session => "session", Console => "console", Both => "both" }
    PagePublish { Never => "never", Host => "host" }
    DispatchDriver { Hub => "hub", Session => "session" }
    ClaudeDriver { Sdk => "sdk", Cli => "cli" }
    ClaudeAuth { Subscription => "subscription", ApiKey => "api_key", None => "none" } // pragma: allowlist secret
    CodexAuth { Subscription => "subscription", ApiKey => "api_key" } // pragma: allowlist secret
    JailProfile { Strict => "strict", Standard => "standard", Trusting => "trusting" }
    FallbackCause {
        RateLimited => "rate_limited",
        Unavailable => "unavailable",
        Entitlement => "entitlement",
    }
    MemoryScope {
        User => "user",
        Workspace => "workspace",
        Project => "project",
        Track => "track",
        Role => "role",
    }
    AcceptVia { Push => "push", HostMerge => "host_merge", Observe => "observe" }
    MergeMethod { Squash => "squash", Rebase => "rebase", Merge => "merge" }
    VcsHost { Github => "github", None => "none" }
    ReleaseTarget { Github => "github", Npm => "npm", Tag => "tag" }
    CoauthorMode { Runtime => "runtime", Disabled => "disabled" }
    StatuslineTheme {
        Ansi => "ansi",
        CatppuccinLatte => "catppuccin-latte",
        CatppuccinFrappe => "catppuccin-frappe",
        CatppuccinMacchiato => "catppuccin-macchiato",
        CatppuccinMocha => "catppuccin-mocha",
        None => "none",
    }
    StatuslineGlyphs { Nerd => "nerd", Unicode => "unicode", Ascii => "ascii" }
    StatuslineInk { Auto => "auto", Dark => "30", Light => "97" }
    WeeklySplit { Auto => "auto", Off => "off" }
    ConsoleTheme { Dark => "dark", Light => "light", Cb => "cb", Auto => "auto" }
    ConsoleGlyphs { Auto => "auto", Ascii => "ascii", Unicode => "unicode" }
    ReflectHeadline { ApiEquivalent => "api_equivalent", Tokens => "tokens" }
    PricingFetch { OnDemand => "on_demand", Never => "never" }
}

/// Builds a table of the fields that are present.
fn table<const N: usize>(fields: [(&str, Option<Value>); N]) -> Value {
    Value::Table(
        fields
            .into_iter()
            .filter_map(|(name, value)| Some((name.to_owned(), value?)))
            .collect(),
    )
}

fn field<T: ToValue>(value: Option<&T>) -> Option<Value> {
    value.map(ToValue::to_value)
}

impl ToValue for Route {
    fn to_value(&self) -> Value {
        table([
            ("provider", field(Some(&self.provider))),
            ("model", field(Some(&self.model))),
            ("effort", field(Some(&self.effort))),
            ("max_turns", field(self.max_turns.as_ref())),
        ])
    }
}

impl ToValue for RouteChoice {
    fn to_value(&self) -> Value {
        match self {
            Self::One(route) => route.to_value(),
            Self::List(routes) => routes.to_value(),
        }
    }
}

impl ToValue for Fallback {
    fn to_value(&self) -> Value {
        table([
            ("on", field(self.on.as_ref())),
            ("to", field(self.to.as_ref())),
        ])
    }
}

impl ToValue for ExtraTools {
    fn to_value(&self) -> Value {
        table([
            ("*", field(self.every_role.as_ref())),
            ("executor", field(self.executor.as_ref())),
            ("researcher", field(self.researcher.as_ref())),
            ("reviewer", field(self.reviewer.as_ref())),
            ("auditor", field(self.auditor.as_ref())),
            ("planner", field(self.planner.as_ref())),
            ("memory", field(self.memory.as_ref())),
        ])
    }
}

impl ToValue for PriceOverride {
    fn to_value(&self) -> Value {
        table([
            ("rates", field(Some(&self.rates))),
            ("effective_from", field(Some(&self.effective_from))),
            ("note", field(Some(&self.note))),
        ])
    }
}

impl ToValue for Rates {
    fn to_value(&self) -> Value {
        table([
            ("input", field(Some(&self.input))),
            ("output", field(Some(&self.output))),
            ("cache_read", field(Some(&self.cache_read))),
            ("cache_write", field(Some(&self.cache_write))),
        ])
    }
}
