//! A Run's route: the provider, model, effort and turn limit it launches
//! with, taken from the first `routing.routes` selector that matches its
//! activity, role and size, and the fall-back taken when that provider's
//! login or runtime cannot take it.

use std::collections::BTreeMap;

use eawf_config::merge::Effective;
use eawf_config::model::{
    AtLeastOne, ClaudeAuth, Fallback, FallbackCause, ModelIds, Provider, Route, RouteChoice,
    Selector,
};
use eawf_model::plan::EffortBucket;
use serde::de::DeserializeOwned;

/// The selector every Run falls back to when no other one matches.
const DEFAULT: &str = "default";

/// The selector whose routes stand in for the other provider when a Run
/// must not run on the provider it would otherwise share.
const REVIEW: &str = "review";

/// Every effort name either provider takes, lowest first: Codex's `none`
/// to `xhigh` and Claude's `low` to `max` on one scale, so a requested
/// effort can be compared with the levels a Codex model lists.
const EFFORT_ORDER: [&str; 7] = ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The activity a Run's typed contract names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Activity {
    /// `research`.
    Research,
    /// `plan`.
    Plan,
    /// `design`.
    Design,
    /// `implement`.
    Implement,
    /// `test`.
    Test,
    /// `review`.
    Review,
    /// `integrate`.
    Integrate,
    /// `commit`.
    Commit,
    /// `release`.
    Release,
    /// `deploy`.
    Deploy,
    /// `operate`.
    Operate,
}

impl Activity {
    /// Returns the name a selector spells the activity with.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Research => "research",
            Self::Plan => "plan",
            Self::Design => "design",
            Self::Implement => "implement",
            Self::Test => "test",
            Self::Review => "review",
            Self::Integrate => "integrate",
            Self::Commit => "commit",
            Self::Release => "release",
            Self::Deploy => "deploy",
            Self::Operate => "operate",
        }
    }
}

/// The role a Run's typed contract names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// `executor`.
    Executor,
    /// `researcher`.
    Researcher,
    /// `reviewer`.
    Reviewer,
    /// `auditor`.
    Auditor,
    /// `planner`.
    Planner,
    /// `memory`: the memory consolidation and capture Runs.
    Memory,
}

impl Role {
    /// Returns the name a selector spells the role with.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Executor => "executor",
            Self::Researcher => "researcher",
            Self::Reviewer => "reviewer",
            Self::Auditor => "auditor",
            Self::Planner => "planner",
            Self::Memory => "memory",
        }
    }
}

/// What a route is resolved for: the activity, role and size of one Run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteQuery {
    /// The Run's activity; `None` only for a host plugin subagent
    /// definition, which matches `*/<role>` or `default`.
    pub activity: Option<Activity>,
    /// The Run's role.
    pub role: Role,
    /// The effort bucket of the Run's Task; `None` for a Run without a
    /// Task, which never matches a sized selector.
    pub size: Option<EffortBucket>,
    /// The provider this Run should not share when the other provider can
    /// take it: the provider that executed most of the Batch for an audit
    /// Run, or the round's lead provider for a research peer reviewer.
    /// When a single matched route names it and the other provider is
    /// certified with its login set, that provider's route from `review`
    /// is taken instead.
    pub other_than: Option<Provider>,
}

/// Why a route did not launch as configured.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cause {
    /// `accounts.claude.auth` is unset. Every Claude route falls back
    /// with this cause, whatever `routing.fallback.on` holds.
    LoginUnset,
    /// `accounts.claude.auth` is `none`: the operator runs Claude Tasks in
    /// their own session, so the route never crosses to Codex.
    LoginNone,
    /// The login is paused for a rate limit.
    RateLimited,
    /// The provider has no certified worker runtime on this machine, or
    /// its launch reported it unavailable.
    Unavailable,
    /// The login lacks the entitlement, such as a Claude launch refused
    /// with `credits_required`.
    Entitlement,
}

impl From<FallbackCause> for Cause {
    fn from(cause: FallbackCause) -> Self {
        match cause {
            FallbackCause::RateLimited => Self::RateLimited,
            FallbackCause::Unavailable => Self::Unavailable,
            FallbackCause::Entitlement => Self::Entitlement,
        }
    }
}

/// What this machine can launch at the moment a route is resolved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Availability {
    /// The providers with a certified worker runtime.
    pub certified: Vec<Provider>,
    /// Each Codex model's `supportedReasoningEfforts` as the certifier
    /// cached them from `model/list`; a model missing here keeps its
    /// requested effort.
    pub codex_efforts: BTreeMap<String, Vec<String>>,
    /// The logins that cannot take a new Run now, each with its cause: a
    /// rate-limit pause, or a typed launch failure of this dispatch.
    pub held: Vec<(Provider, FallbackCause)>,
}

/// The routing settings of one effective configuration, read and checked
/// once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteSettings {
    routes: BTreeMap<Selector, RouteChoice>,
    default: (Selector, RouteChoice),
    fallback_on: Vec<FallbackCause>,
    fallback_to: Vec<Provider>,
    claude_models: ModelIds,
    codex_models: ModelIds,
    claude_auth: Option<ClaudeAuth>,
}

/// A routing setting that cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RouteError {
    /// A key is unset or its value does not have the setting's type.
    #[error("{key} cannot be read: {message}")]
    Setting {
        /// The dotted key.
        key: String,
        /// Why it cannot be read.
        message: String,
    },
    /// A route names a model its provider's model list does not hold.
    #[error(
        "routing.routes.{selector} names model {model}, which providers.{}.models does not list",
        provider_name(*provider)
    )]
    ModelNotAllowed {
        /// The selector holding the route.
        selector: String,
        /// The route's provider.
        provider: Provider,
        /// The refused model id.
        model: String,
    },
    /// A selector holds an empty list of routes.
    #[error("routing.routes.{selector} holds no route")]
    EmptyList {
        /// The selector.
        selector: String,
    },
}

/// The route a Run resolved to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolution {
    /// The selector that matched, which `run.launch` names.
    pub selector: Selector,
    /// One outcome per route of the selector, in its order. A list
    /// selector such as `review` runs each and requires all to pass; a
    /// Run kind that runs once takes the first.
    pub outcomes: Vec<Outcome>,
}

/// How one route of a Resolution goes ahead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Launch a worker.
    Launch(Launch),
    /// Answer the dispatch with `driver_fallback: session`: the operator's
    /// own session runs the Task. A caller with no operator surface leaves
    /// a `login_unset` Run blocked on its login question instead.
    Session {
        /// Why the route could not launch.
        cause: Cause,
    },
    /// No provider can take the Run now; it stays queued.
    Held {
        /// Why the route could not launch.
        cause: Cause,
    },
}

/// The worker launch of one route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    /// The provider launched; its own `accounts.<p>.auth` applies.
    pub provider: Provider,
    /// The model id.
    pub model: String,
    /// The effort the route asked for.
    pub effort_requested: String,
    /// The effort passed to the worker: for Codex, mapped onto the levels
    /// the model lists.
    pub effort: String,
    /// The turn limit; `None` means none.
    pub max_turns: Option<AtLeastOne>,
    /// The cause when the Run fell back from its configured route.
    pub fallback: Option<Cause>,
}

/// Why a provider cannot take a route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Block {
    /// Its login is unset or `none`.
    Login(Cause),
    /// It has no certified runtime.
    Uncertified,
    /// Its login is held.
    Held(FallbackCause),
}

impl Block {
    fn cause(self) -> Cause {
        match self {
            Self::Login(cause) => cause,
            Self::Uncertified => Cause::Unavailable,
            Self::Held(cause) => cause.into(),
        }
    }
}

impl RouteSettings {
    /// Reads `routing.routes`, `routing.fallback`, `providers.<p>.models`
    /// and `accounts.claude.auth` from `effective`, and checks every route
    /// against its provider's model list.
    ///
    /// # Errors
    ///
    /// Returns [`RouteError::Setting`] when a key other than
    /// `accounts.claude.auth` is unset, when a value does not have its
    /// setting's type, or when `routing.routes` has no `default` entry;
    /// [`RouteError::ModelNotAllowed`] for a route whose model is not in
    /// `providers.<p>.models`; [`RouteError::EmptyList`] for a selector
    /// holding an empty list.
    pub fn read(effective: &Effective) -> Result<Self, RouteError> {
        let routes: BTreeMap<Selector, RouteChoice> = required(effective, "routing.routes")?;
        let fallback: Fallback = required(effective, "routing.fallback")?;
        let default = routes
            .iter()
            .find(|(selector, _)| selector.as_str() == DEFAULT)
            .map(|(selector, choice)| (selector.clone(), choice.clone()))
            .ok_or_else(|| RouteError::Setting {
                key: format!("routing.routes.{DEFAULT}"),
                message: "unset".to_owned(),
            })?;
        let settings = Self {
            default,
            fallback_on: fallback.on.unwrap_or_default(),
            fallback_to: fallback.to.unwrap_or_default(),
            claude_models: required(effective, "providers.claude.models")?,
            codex_models: required(effective, "providers.codex.models")?,
            claude_auth: setting(effective, "accounts.claude.auth")?,
            routes,
        };
        for (selector, choice) in &settings.routes {
            let routes = routes_of(choice);
            if routes.is_empty() {
                return Err(RouteError::EmptyList {
                    selector: selector.to_string(),
                });
            }
            for route in routes {
                if !settings.models(route.provider).ids().contains(&route.model) {
                    return Err(RouteError::ModelNotAllowed {
                        selector: selector.to_string(),
                        provider: route.provider,
                        model: route.model.clone(),
                    });
                }
            }
        }
        Ok(settings)
    }

    fn models(&self, provider: Provider) -> &ModelIds {
        match provider {
            Provider::Claude => &self.claude_models,
            Provider::Codex => &self.codex_models,
        }
    }

    /// The first selector, in the six-form order, that `query` matches.
    fn matching(&self, query: &RouteQuery) -> (&Selector, &RouteChoice) {
        let role = query.role.name();
        let mut candidates = Vec::with_capacity(5);
        if let Some(activity) = query.activity.map(Activity::name) {
            if let Some(size) = query.size.map(size_name) {
                candidates.push(format!("{activity}/{role}@{size}"));
                candidates.push(format!("{activity}@{size}"));
            }
            candidates.push(format!("{activity}/{role}"));
            candidates.push(activity.to_owned());
        }
        candidates.push(format!("*/{role}"));
        candidates
            .iter()
            .find_map(|candidate| self.entry(candidate))
            .unwrap_or((&self.default.0, &self.default.1))
    }

    fn entry(&self, selector: &str) -> Option<(&Selector, &RouteChoice)> {
        self.routes.iter().find(|(key, _)| key.as_str() == selector)
    }

    fn block(&self, availability: &Availability, provider: Provider) -> Option<Block> {
        if provider == Provider::Claude {
            match self.claude_auth {
                None => return Some(Block::Login(Cause::LoginUnset)),
                Some(ClaudeAuth::None) => return Some(Block::Login(Cause::LoginNone)),
                Some(ClaudeAuth::Subscription | ClaudeAuth::ApiKey) => {}
            }
        }
        if !availability.certified.contains(&provider) {
            return Some(Block::Uncertified);
        }
        availability
            .held
            .iter()
            .find(|(held, _)| *held == provider)
            .map(|(_, cause)| Block::Held(*cause))
    }

    /// The other provider's route from `review`, when that provider can
    /// launch now.
    fn other_review_route(&self, availability: &Availability, avoid: Provider) -> Option<&Route> {
        let other = match avoid {
            Provider::Claude => Provider::Codex,
            Provider::Codex => Provider::Claude,
        };
        if self.block(availability, other).is_some() {
            return None;
        }
        let (_, choice) = self.entry(REVIEW)?;
        routes_of(choice)
            .iter()
            .find(|route| route.provider == other)
    }

    fn outcome(&self, availability: &Availability, route: &Route) -> Outcome {
        let Some(block) = self.block(availability, route.provider) else {
            return Outcome::Launch(launch(availability, route, None));
        };
        let cause = block.cause();
        // `login_none` can be neither, so it never crosses to Codex.
        let reroutes = cause == Cause::LoginUnset
            || self.fallback_on.iter().any(|on| Cause::from(*on) == cause);
        let target = reroutes
            .then(|| {
                self.fallback_to.iter().copied().find(|provider| {
                    *provider != route.provider && self.block(availability, *provider).is_none()
                })
            })
            .flatten();
        match (target, block) {
            (Some(provider), _) => {
                // The provider's strongest model, first in its list, which
                // ModelIds keeps non-empty.
                let fallback = Route {
                    provider,
                    model: self.models(provider).ids()[0].clone(),
                    effort: route.effort.clone(),
                    max_turns: route.max_turns,
                };
                Outcome::Launch(launch(availability, &fallback, Some(cause)))
            }
            (None, Block::Login(_) | Block::Uncertified) => Outcome::Session { cause },
            (None, Block::Held(_)) => Outcome::Held { cause },
        }
    }
}

/// Resolves the route of the Run `query` describes.
///
/// The first matching selector of `<activity>/<role>@<size>`,
/// `<activity>@<size>`, `<activity>/<role>`, `<activity>`, `*/<role>` and
/// `default` wins. Each of its routes then launches as configured, falls
/// back to the first provider of `routing.fallback.to` that is certified,
/// not held and has its own login set, or goes to the operator's session
/// or the queue; a fall-back never launches on a login the target
/// provider has not declared. `availability` is the machine's state at
/// dispatch.
///
/// Returns the matched selector and one outcome per route.
#[must_use]
pub fn resolve(
    settings: &RouteSettings,
    availability: &Availability,
    query: &RouteQuery,
) -> Resolution {
    let (selector, choice) = settings.matching(query);
    let outcomes = match (choice, query.other_than) {
        (RouteChoice::One(route), Some(avoid)) if route.provider == avoid => {
            let route = settings
                .other_review_route(availability, avoid)
                .unwrap_or(route);
            vec![settings.outcome(availability, route)]
        }
        (RouteChoice::One(route), _) => vec![settings.outcome(availability, route)],
        (RouteChoice::List(routes), _) => routes
            .iter()
            .map(|route| settings.outcome(availability, route))
            .collect(),
    };
    Resolution {
        selector: selector.clone(),
        outcomes,
    }
}

fn launch(availability: &Availability, route: &Route, fallback: Option<Cause>) -> Launch {
    let effort = match route.provider {
        Provider::Claude => route.effort.clone(),
        Provider::Codex => availability.codex_efforts.get(&route.model).map_or_else(
            || route.effort.clone(),
            |levels| codex_effort(&route.effort, levels),
        ),
    };
    Launch {
        provider: route.provider,
        model: route.model.clone(),
        effort_requested: route.effort.clone(),
        effort,
        max_turns: route.max_turns,
        fallback,
    }
}

/// Maps `requested` onto `levels`: the requested effort when listed,
/// else the highest listed level not above it, else the lowest listed
/// level. An effort name outside [`EFFORT_ORDER`] ranks above every known
/// one; an empty `levels` keeps `requested`.
fn codex_effort(requested: &str, levels: &[String]) -> String {
    let rank = |effort: &str| {
        EFFORT_ORDER
            .iter()
            .position(|known| *known == effort)
            .unwrap_or(EFFORT_ORDER.len())
    };
    if levels.iter().any(|level| level == requested) {
        return requested.to_owned();
    }
    let cap = rank(requested);
    levels
        .iter()
        .filter(|level| rank(level) <= cap)
        .max_by_key(|level| rank(level))
        .or_else(|| levels.iter().min_by_key(|level| rank(level)))
        .map_or_else(|| requested.to_owned(), Clone::clone)
}

fn routes_of(choice: &RouteChoice) -> &[Route] {
    match choice {
        RouteChoice::One(route) => std::slice::from_ref(route),
        RouteChoice::List(routes) => routes,
    }
}

const fn size_name(size: EffortBucket) -> &'static str {
    match size {
        EffortBucket::Xs => "XS",
        EffortBucket::S => "S",
        EffortBucket::M => "M",
        EffortBucket::L => "L",
        EffortBucket::Xl => "XL",
    }
}

const fn provider_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => "claude",
        Provider::Codex => "codex",
    }
}

/// Reads `key` of `effective` as `T`; `None` when no layer sets it and it
/// has no built-in value.
fn setting<T: DeserializeOwned>(effective: &Effective, key: &str) -> Result<Option<T>, RouteError> {
    effective
        .settings
        .get(key)
        .and_then(|resolved| resolved.value.clone())
        .map(|value| {
            value.try_into().map_err(|error| RouteError::Setting {
                key: key.to_owned(),
                message: error.to_string(),
            })
        })
        .transpose()
}

fn required<T: DeserializeOwned>(effective: &Effective, key: &str) -> Result<T, RouteError> {
    setting(effective, key)?.ok_or_else(|| RouteError::Setting {
        key: key.to_owned(),
        message: "unset".to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use eawf_config::catalogue::CATALOGUE;
    use eawf_config::load::{self, LayerInputs, LayerText};
    use eawf_config::merge;

    const BARE: &str = "schema_version = \"2.0\"\n";
    const SUBSCRIPTION: &str =
        "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"subscription\"\n";
    const LOGIN_NONE: &str = "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"none\"\n";

    fn effective(user: &str) -> Effective {
        let inputs = LayerInputs {
            user: Some(LayerText {
                file: "user",
                text: user,
            }),
            ..LayerInputs::default()
        };
        let layers = load::layers(&CATALOGUE, &inputs).unwrap();
        merge::resolve(&CATALOGUE, &layers, &BTreeMap::new())
    }

    fn settings(user: &str) -> RouteSettings {
        RouteSettings::read(&effective(user)).unwrap()
    }

    fn certified(providers: &[Provider]) -> Availability {
        Availability {
            certified: providers.to_vec(),
            ..Availability::default()
        }
    }

    fn both() -> Availability {
        certified(&[Provider::Claude, Provider::Codex])
    }

    fn query(activity: Option<Activity>, role: Role, size: Option<EffortBucket>) -> RouteQuery {
        RouteQuery {
            activity,
            role,
            size,
            other_than: None,
        }
    }

    fn launch_of(
        provider: Provider,
        model: &str,
        effort: &str,
        fallback: Option<Cause>,
    ) -> Outcome {
        Outcome::Launch(Launch {
            provider,
            model: model.to_owned(),
            effort_requested: effort.to_owned(),
            effort: effort.to_owned(),
            max_turns: None,
            fallback,
        })
    }

    fn opus() -> Outcome {
        launch_of(Provider::Claude, "claude-opus-5-5", "high", None)
    }

    fn sonnet() -> Outcome {
        launch_of(Provider::Claude, "claude-sonnet-5-5", "medium", None)
    }

    fn sol() -> Outcome {
        launch_of(Provider::Codex, "gpt-6.1-sol", "high", None)
    }

    fn selected(resolution: &Resolution) -> (&str, &[Outcome]) {
        (resolution.selector.as_str(), &resolution.outcomes)
    }

    fn implement(size: Option<EffortBucket>) -> RouteQuery {
        query(Some(Activity::Implement), Role::Executor, size)
    }

    #[test]
    fn builtin_table_resolves_every_row_of_who_uses_which_route() {
        use Activity::{Design, Implement, Operate, Plan, Research, Review, Test};
        use EffortBucket::{L, M, S, Xl, Xs};
        use Role::{Auditor, Executor, Memory, Planner, Researcher, Reviewer};
        let settings = settings(SUBSCRIPTION);
        let both = both();
        let codex_only = certified(&[Provider::Codex]);
        let after_codex = |q: RouteQuery| RouteQuery {
            other_than: Some(Provider::Codex),
            ..q
        };
        let rows = [
            (
                "planner",
                query(Some(Plan), Planner, None),
                &both,
                "default",
                vec![opus()],
            ),
            (
                "executor XS",
                implement(Some(Xs)),
                &both,
                "implement@XS",
                vec![sonnet()],
            ),
            (
                "executor S",
                implement(Some(S)),
                &both,
                "implement@S",
                vec![sonnet()],
            ),
            (
                "executor M",
                implement(Some(M)),
                &both,
                "implement",
                vec![opus()],
            ),
            (
                "executor L",
                implement(Some(L)),
                &both,
                "implement",
                vec![opus()],
            ),
            (
                "executor XL",
                implement(Some(Xl)),
                &both,
                "implement",
                vec![opus()],
            ),
            (
                "test executor",
                query(Some(Test), Executor, Some(S)),
                &both,
                "default",
                vec![opus()],
            ),
            (
                "audit",
                query(Some(Review), Auditor, None),
                &both,
                "review/auditor",
                vec![sol()],
            ),
            (
                "audit of a Codex-executed Batch",
                after_codex(query(Some(Review), Auditor, None)),
                &both,
                "review/auditor",
                vec![opus()],
            ),
            (
                "review",
                query(Some(Review), Reviewer, None),
                &both,
                "review",
                vec![opus(), sol()],
            ),
            (
                "research lead",
                query(Some(Research), Researcher, None),
                &both,
                "research",
                vec![sol()],
            ),
            (
                "research peer reviewer",
                after_codex(query(Some(Research), Researcher, None)),
                &both,
                "research",
                vec![opus()],
            ),
            (
                "research peer reviewer with Codex only",
                after_codex(query(Some(Research), Researcher, None)),
                &codex_only,
                "research",
                vec![sol()],
            ),
            (
                "spike builder",
                implement(None),
                &both,
                "implement",
                vec![opus()],
            ),
            (
                "spike verifier",
                query(Some(Implement), Auditor, None),
                &both,
                "implement",
                vec![opus()],
            ),
            (
                "mockup",
                query(Some(Design), Executor, None),
                &both,
                "default",
                vec![opus()],
            ),
            (
                "memory",
                query(Some(Operate), Memory, None),
                &both,
                "default",
                vec![opus()],
            ),
            (
                "host subagent",
                query(None, Reviewer, None),
                &both,
                "default",
                vec![opus()],
            ),
        ];
        for (row, query, availability, selector, outcomes) in rows {
            let resolution = resolve(&settings, availability, &query);
            assert_eq!(
                selected(&resolution),
                (selector, outcomes.as_slice()),
                "{row}"
            );
        }
        let tier_two = resolve(&settings, &both, &query(Some(Review), Reviewer, None));
        assert_eq!(
            tier_two.outcomes.first(),
            Some(&opus()),
            "tier 2 jail reviewer"
        );
    }

    #[test]
    fn route_names_the_matched_selector_for_an_xs_and_an_m_task() {
        let settings = settings(SUBSCRIPTION);
        let xs = resolve(&settings, &both(), &implement(Some(EffortBucket::Xs)));
        let m = resolve(&settings, &both(), &implement(Some(EffortBucket::M)));
        assert_eq!(selected(&xs), ("implement@XS", [sonnet()].as_slice()));
        assert_eq!(selected(&m), ("implement", [opus()].as_slice()));
    }

    #[test]
    fn route_selector_order_runs_from_sized_role_to_role_wildcard_to_default() {
        let settings = settings(concat!(
            "schema_version = \"2.0\"\n",
            "[accounts.claude]\nauth = \"subscription\"\n",
            "[routing.routes]\n",
            "\"test/executor@L\" = { provider = \"claude\", model = \"claude-haiku-5-5\", effort = \"low\" }\n",
            "\"test@L\" = { provider = \"claude\", model = \"claude-sonnet-5-5\", effort = \"low\" }\n",
            "\"test/executor\" = { provider = \"claude\", model = \"claude-sonnet-5-5\", effort = \"high\" }\n",
            "\"*/auditor\" = { provider = \"claude\", model = \"claude-haiku-5-5\", effort = \"max\", max_turns = 7 }\n",
        ));
        let both = both();
        let test = |role, size| resolve(&settings, &both, &query(Some(Activity::Test), role, size));
        let selector = |role, size| test(role, size).selector.as_str().to_owned();
        assert_eq!(
            selector(Role::Executor, Some(EffortBucket::L)),
            "test/executor@L"
        );
        assert_eq!(selector(Role::Auditor, Some(EffortBucket::L)), "test@L");
        assert_eq!(
            selector(Role::Executor, Some(EffortBucket::M)),
            "test/executor"
        );
        assert_eq!(selector(Role::Executor, None), "test/executor");
        assert_eq!(selector(Role::Planner, None), "default");
        let audit = test(Role::Auditor, None);
        assert_eq!(audit.selector.as_str(), "*/auditor");
        assert!(matches!(
            audit.outcomes.as_slice(),
            [Outcome::Launch(Launch { max_turns: Some(turns), .. })] if turns.get() == 7
        ));
    }

    #[test]
    fn route_falls_back_to_codex_with_login_unset_when_claude_auth_is_unset() {
        let settings = settings(BARE);
        let implement = implement(Some(EffortBucket::M));
        let resolution = resolve(&settings, &both(), &implement);
        assert_eq!(
            selected(&resolution),
            (
                "implement",
                [launch_of(
                    Provider::Codex,
                    "gpt-6.1-sol",
                    "high",
                    Some(Cause::LoginUnset)
                )]
                .as_slice()
            )
        );
        assert_eq!(
            resolve(&settings, &certified(&[Provider::Claude]), &implement).outcomes,
            vec![Outcome::Session {
                cause: Cause::LoginUnset
            }]
        );
    }

    #[test]
    fn route_answers_session_with_login_none_and_never_crosses_to_codex() {
        let resolution = resolve(
            &settings(LOGIN_NONE),
            &both(),
            &implement(Some(EffortBucket::M)),
        );
        assert_eq!(
            resolution.outcomes,
            vec![Outcome::Session {
                cause: Cause::LoginNone
            }]
        );
    }

    #[test]
    fn route_reroutes_a_held_login_by_routing_fallback_and_holds_without_a_target() {
        let settings = settings(SUBSCRIPTION);
        let implement = implement(Some(EffortBucket::M));
        let held = |held: Vec<(Provider, FallbackCause)>| Availability { held, ..both() };
        assert_eq!(
            resolve(
                &settings,
                &held(vec![(Provider::Claude, FallbackCause::RateLimited)]),
                &implement
            )
            .outcomes,
            vec![launch_of(
                Provider::Codex,
                "gpt-6.1-sol",
                "high",
                Some(Cause::RateLimited)
            )]
        );
        let both_limited = held(vec![
            (Provider::Claude, FallbackCause::RateLimited),
            (Provider::Codex, FallbackCause::RateLimited),
        ]);
        assert_eq!(
            resolve(&settings, &both_limited, &implement).outcomes,
            vec![Outcome::Held {
                cause: Cause::RateLimited
            }]
        );
        // The built-in fallback.on holds rate_limited and unavailable only.
        assert_eq!(
            resolve(
                &settings,
                &held(vec![(Provider::Claude, FallbackCause::Entitlement)]),
                &implement
            )
            .outcomes,
            vec![Outcome::Held {
                cause: Cause::Entitlement
            }]
        );
    }

    #[test]
    fn route_without_a_certified_runtime_falls_back_as_unavailable_or_goes_to_session() {
        let settings = settings(SUBSCRIPTION);
        let implement = implement(None);
        assert_eq!(
            resolve(&settings, &certified(&[Provider::Codex]), &implement).outcomes,
            vec![launch_of(
                Provider::Codex,
                "gpt-6.1-sol",
                "high",
                Some(Cause::Unavailable)
            )]
        );
        assert_eq!(
            resolve(&settings, &certified(&[]), &implement).outcomes,
            vec![Outcome::Session {
                cause: Cause::Unavailable
            }]
        );
    }

    #[test]
    fn route_never_falls_back_onto_a_claude_login_that_is_unset_or_none() {
        let research = query(Some(Activity::Research), Role::Researcher, None);
        let codex_limited = Availability {
            held: vec![(Provider::Codex, FallbackCause::RateLimited)],
            ..both()
        };
        for user in [BARE, LOGIN_NONE] {
            assert_eq!(
                resolve(&settings(user), &codex_limited, &research).outcomes,
                vec![Outcome::Held {
                    cause: Cause::RateLimited
                }],
                "{user}"
            );
        }
        assert_eq!(
            resolve(&settings(SUBSCRIPTION), &codex_limited, &research).outcomes,
            vec![launch_of(
                Provider::Claude,
                "claude-opus-5-5",
                "high",
                Some(Cause::RateLimited)
            )]
        );
    }

    #[test]
    fn route_maps_a_codex_effort_above_the_model_levels_down_to_its_highest() {
        let settings = settings(concat!(
            "schema_version = \"2.0\"\n",
            "[routing.routes]\n",
            "research = { provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"max\" }\n",
        ));
        let availability = Availability {
            codex_efforts: BTreeMap::from([(
                "gpt-6.1-sol".to_owned(),
                vec!["low".to_owned(), "medium".to_owned(), "high".to_owned()],
            )]),
            ..both()
        };
        let resolution = resolve(
            &settings,
            &availability,
            &query(Some(Activity::Research), Role::Researcher, None),
        );
        assert!(matches!(
            resolution.outcomes.as_slice(),
            [Outcome::Launch(Launch { effort_requested, effort, .. })]
                if effort_requested == "max" && effort == "high"
        ));
    }

    #[test]
    fn route_codex_effort_keeps_a_listed_level_and_lifts_one_below_every_level() {
        let levels = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            codex_effort("medium", &levels(&["low", "medium", "high"])),
            "medium"
        );
        assert_eq!(
            codex_effort("xhigh", &levels(&["low", "medium", "high"])),
            "high"
        );
        assert_eq!(codex_effort("high", &levels(&["medium", "low"])), "medium");
        assert_eq!(codex_effort("minimal", &levels(&["low", "medium"])), "low");
        assert_eq!(codex_effort("high", &levels(&["high"])), "high");
        assert_eq!(codex_effort("high", &[]), "high");
    }

    #[test]
    fn route_read_refuses_a_route_whose_model_its_provider_does_not_list() {
        let user = concat!(
            "schema_version = \"2.0\"\n",
            "[routing.routes]\n",
            "test = { provider = \"codex\", model = \"claude-opus-5-5\", effort = \"high\" }\n",
        );
        assert_eq!(
            RouteSettings::read(&effective(user)),
            Err(RouteError::ModelNotAllowed {
                selector: "test".to_owned(),
                provider: Provider::Codex,
                model: "claude-opus-5-5".to_owned(),
            })
        );
    }

    #[test]
    fn route_read_refuses_a_selector_holding_an_empty_list() {
        let user = "schema_version = \"2.0\"\n[routing.routes]\nreview = []\n";
        assert_eq!(
            RouteSettings::read(&effective(user)),
            Err(RouteError::EmptyList {
                selector: "review".to_owned()
            })
        );
    }

    #[test]
    fn route_read_refuses_an_unset_or_mistyped_routing_table() {
        let mut effective = effective(BARE);
        let integer = effective.settings.get("hub.max_runs").cloned().unwrap();
        effective
            .settings
            .insert("routing.routes".to_owned(), integer);
        assert!(matches!(
            RouteSettings::read(&effective),
            Err(RouteError::Setting { key, .. }) if key == "routing.routes"
        ));
        effective.settings.remove("routing.routes");
        assert!(matches!(
            RouteSettings::read(&effective),
            Err(RouteError::Setting { key, .. }) if key == "routing.routes"
        ));
    }

    #[test]
    fn route_read_refuses_a_routing_table_without_default() {
        let mut effective = effective(BARE);
        let routes = effective.settings.get_mut("routing.routes").unwrap();
        let table = routes
            .value
            .as_mut()
            .and_then(|v| v.as_table_mut())
            .unwrap();
        table.remove(DEFAULT);
        assert!(matches!(
            RouteSettings::read(&effective),
            Err(RouteError::Setting { key, .. }) if key == "routing.routes.default"
        ));
    }

    /// Dispatch through the hub, whose worker fixture runs on Linux only.
    #[cfg(target_os = "linux")]
    mod dispatched {
        use std::sync::Arc;

        use eawf_model::urn::{EntityKey, Urn, UrnTarget};
        use serde_json::{Value, json};

        use super::SUBSCRIPTION;
        use crate::ops::Call;
        use crate::worker::supervise::tests::{Fixture, TestResult, scenario};

        /// Calls `method` on the fixture's hub from its main checkout.
        async fn call(
            fixture: &Fixture,
            method: &str,
            mut params: Value,
        ) -> Result<Value, Box<dyn std::error::Error>> {
            params["cwd"] = json!(fixture.main);
            let call = Call {
                hub: Arc::clone(&fixture.hub),
                params,
            };
            Ok(fixture.hub.dispatch.call(method, call).await?)
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn route_of_a_dispatched_xs_implement_task_is_its_sized_row_named_on_run_launch()
        -> TestResult {
            let fixture = Fixture::new(scenario("report")?, SUBSCRIPTION).await?;
            let task = "ABC-0002";
            let urn = Urn::new(UrnTarget::Entity {
                workspace: "ABC".parse()?,
                project: "ABC".parse()?,
                repository: "ABC".parse()?,
                key: EntityKey::Task(task.parse()?),
            })?;
            let created = call(
                &fixture,
                "domain.task.create",
                json!({
                    "urn": urn.to_string(),
                    "expected_revision": 0,
                    "idempotency_key": "xs-task",
                    "actor": "operator:OP-0001",
                    "spec": {"key": task, "title": "Size it", "intent": "Small work.", "effort_bucket": "XS"},
                }),
            )
            .await?;
            assert_eq!(created["status"], "ok", "{created}");
            let answer = call(
                &fixture,
                "runtime.task.dispatch",
                json!({"task": task, "idempotency_key": "xs-dispatch"}),
            )
            .await?;
            let run = answer["run"].as_str().ok_or("no Run")?.to_owned();

            let launch = fixture.wait_for("run.launch", &run, |_| true).await?;
            assert_eq!(launch["selector"], "implement@XS", "{launch}");
            assert_eq!(launch["model"], "claude-sonnet-5-5", "{launch}");
            assert_eq!(launch["effort_requested"], "medium", "{launch}");
            fixture.ended(&run).await?;
            Ok(())
        }
    }
}
