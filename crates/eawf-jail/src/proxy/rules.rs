//! The per-connection egress decision: the host classes, their order and
//! what each profile makes of them.

use std::collections::HashSet;
use std::sync::{Mutex, PoisonError};

use eawf_hook::rules::RuleId;

use crate::activity::EgressClass;
use crate::policy::{JailPolicy, Profile};
use crate::provider::Provider;
use crate::proxy::host::Host;
use crate::refusal::{Refusal, RefusalError};

/// The hosts of class `provider` for a Claude Run: the API and the two
/// token refresh hosts.
const CLAUDE_HOSTS: [&str; 3] = ["api.anthropic.com", "claude.ai", "platform.claude.com"];

/// The hosts of class `provider` for a Codex Run.
const CODEX_HOSTS: [&str; 2] = ["chatgpt.com", "api.openai.com"];

/// The hosts of class `registry`, each matched exactly.
const REGISTRY_HOSTS: [&str; 6] = [
    "pypi.org",
    "files.pythonhosted.org",
    "registry.npmjs.org",
    "crates.io",
    "index.crates.io",
    "static.crates.io",
];

/// The domains of class `docs`; a domain matches itself and every host
/// below it.
const DOCS_DOMAINS: [&str; 18] = [
    "claude.com",
    "anthropic.com",
    "openai.com",
    "chatgpt.com",
    "github.com",
    "githubusercontent.com",
    "github.io",
    "microsoft.com",
    "docs.rs",
    "rust-lang.org",
    "crates.io",
    "python.org",
    "pypi.org",
    "npmjs.com",
    "nodejs.org",
    "mozilla.org",
    "astral.sh",
    "readthedocs.io",
];

/// Why a class closed by the activity table refuses.
const CLOSED_FOR_ACTIVITY: &str = "is closed for this Run's activity";

/// Why a class the strict profile closes refuses.
const CLOSED_UNDER_STRICT: &str = "is closed under the strict profile";

/// The class a requested host falls in, which a decision record names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostClass {
    /// A class an activity can open.
    Open(EgressClass),
    /// The exact host of `origin`, which only the hub reaches.
    GitRemote,
    /// A local, private, link-local or metadata address.
    Local,
}

/// The hub's grants for one Run: the hosts of `network.allow.run` (or
/// `network.allow.gate` for a gate) and every sealed `egress_request`
/// answer still in scope. The proxy only asks; it never writes a grant.
pub trait Grants: Send + Sync {
    /// Returns whether `host` on `port` is granted to the Run now. A grant
    /// of scope `once` is spent by the call that returns `true`.
    fn is_granted(&self, host: &Host, port: u16) -> bool;
}

/// How many new registrable domains a `research` job opens by rule under
/// the `standard` profile before a reviewer decides each further one.
pub const RESEARCH_QUOTA: usize = 20;

/// The research quota of one skill job, or of one research Task Run with
/// no job: the registrable domains it has opened by rule. The hub keeps
/// one per job and hands it to the proxy of every Run of that job, so the
/// count is shared.
#[derive(Debug, Default)]
pub struct ResearchQuota {
    domains: Mutex<HashSet<String>>,
}

impl ResearchQuota {
    /// Returns whether `domain` is open under the quota: it was opened
    /// before, or it is new and the count is under [`RESEARCH_QUOTA`], in
    /// which case it is counted now.
    fn admit(&self, domain: &str) -> bool {
        let mut domains = self.domains.lock().unwrap_or_else(PoisonError::into_inner);
        if domains.contains(domain) {
            return true;
        }
        if domains.len() >= RESEARCH_QUOTA {
            return false;
        }
        domains.insert(domain.to_owned());
        true
    }
}

/// How the proxy answered one request: an allow under its row, or the
/// typed refusal the agent and the decision record see.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// The tunnel opens under this allowing row.
    Allow(RuleId),
    /// The request is refused with status 403.
    Deny(Refusal),
}

/// One boundary decision of the proxy, as it reaches the decision
/// recorder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressDecision {
    /// The canonical host, or the requested host with every byte outside
    /// printable ASCII escaped when it did not canonicalise.
    pub host: String,
    /// The requested port; absent when the request did not parse.
    pub port: Option<u16>,
    /// The class of the host; absent when it did not canonicalise.
    pub target_class: Option<HostClass>,
    /// Allowed or refused, and under which row.
    pub verdict: Verdict,
}

/// The rules one Run's proxy applies, compiled from its policy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EgressRules {
    profile: Profile,
    classes: &'static [EgressClass],
    provider: Provider,
    git_remote: Option<Host>,
}

impl EgressRules {
    /// Builds the rules of a Run under `policy`, driving `provider`, in a
    /// repository whose `origin` is on `git_remote` (absent when it has no
    /// `origin` or the remote is a local path).
    #[must_use]
    pub const fn new(policy: &JailPolicy, provider: Provider, git_remote: Option<Host>) -> Self {
        Self {
            profile: policy.profile,
            classes: policy.net.egress_classes,
            provider,
            git_remote,
        }
    }

    /// Decides one `CONNECT` to `host` on `port`.
    ///
    /// The order is fixed: a local address is refused, then the exact host
    /// of `origin`, both whatever else the host matches; then the host's
    /// open class decides, provider first, then a grant, then `registry`,
    /// `docs` and `web`, under the profile's rule for each. A host in no
    /// class open for the Run gets the default deny. Under the `standard`
    /// profile a `web` host is open while its registrable domain fits in
    /// `quota`.
    ///
    /// # Errors
    ///
    /// Returns a [`RefusalError`] when a refusing row names no remedy,
    /// which no egress row does.
    pub fn decide(
        &self,
        host: &Host,
        port: u16,
        grants: &dyn Grants,
        quota: &ResearchQuota,
    ) -> Result<EgressDecision, RefusalError> {
        let (class, verdict) = self.classify(host, port, grants, quota)?;
        Ok(EgressDecision {
            host: host.to_string(),
            port: Some(port),
            target_class: Some(class),
            verdict,
        })
    }

    fn classify(
        &self,
        host: &Host,
        port: u16,
        grants: &dyn Grants,
        quota: &ResearchQuota,
    ) -> Result<(HostClass, Verdict), RefusalError> {
        if host.is_local() {
            let refusal = Refusal::new(
                RuleId::EgressLocal,
                "the host is a local, private, link-local or metadata address, class local",
            )?;
            return Ok((HostClass::Local, Verdict::Deny(refusal)));
        }
        if self.git_remote.as_ref() == Some(host) {
            let refusal = Refusal::new(
                RuleId::EgressGitRemote,
                "the host is the host of origin, class git_remote, which only the hub reaches",
            )?;
            return Ok((HostClass::GitRemote, Verdict::Deny(refusal)));
        }
        let name = host.name();
        if name.is_some_and(|name| self.provider_hosts().contains(&name)) {
            return Ok(open(EgressClass::Provider, RuleId::EgressAllowList));
        }
        if self.is_open(EgressClass::Granted) && grants.is_granted(host, port) {
            return Ok(open(EgressClass::Granted, RuleId::EgressAllowList));
        }
        if name.is_some_and(|name| REGISTRY_HOSTS.contains(&name)) {
            self.registry()
        } else if name.is_some_and(in_docs) {
            self.docs()
        } else {
            self.web(host, quota)
        }
    }

    fn registry(&self) -> Result<(HostClass, Verdict), RefusalError> {
        let (class, name) = (EgressClass::Registry, "registry");
        if !self.is_open(class) {
            return closed(class, name, CLOSED_FOR_ACTIVITY);
        }
        if self.profile == Profile::Strict {
            let refusal = Refusal::new(
                RuleId::EgressReviewDomain,
                "host class registry is reviewed on first use under the strict profile",
            )?;
            return Ok((HostClass::Open(class), Verdict::Deny(refusal)));
        }
        Ok(open(class, RuleId::EgressAllowList))
    }

    fn docs(&self) -> Result<(HostClass, Verdict), RefusalError> {
        let (class, name) = (EgressClass::Docs, "docs");
        if !self.is_open(class) {
            return closed(class, name, CLOSED_FOR_ACTIVITY);
        }
        if self.profile == Profile::Strict {
            return closed(class, name, CLOSED_UNDER_STRICT);
        }
        Ok(open(class, RuleId::EgressAllowList))
    }

    fn web(
        &self,
        host: &Host,
        quota: &ResearchQuota,
    ) -> Result<(HostClass, Verdict), RefusalError> {
        let (class, name) = (EgressClass::Web, "web");
        if !self.is_open(class) {
            return closed(class, name, CLOSED_FOR_ACTIVITY);
        }
        match self.profile {
            Profile::Strict => closed(class, name, CLOSED_UNDER_STRICT),
            Profile::Standard if quota.admit(&host.registrable_domain()) => {
                Ok(open(class, RuleId::EgressResearchQuota))
            }
            Profile::Standard => {
                let refusal = Refusal::new(
                    RuleId::EgressReviewDomain,
                    "host class web: the research quota of new domains is spent, so a reviewer \
                     decides this domain",
                )?;
                Ok((HostClass::Open(class), Verdict::Deny(refusal)))
            }
            Profile::Trusting => Ok(open(class, RuleId::EgressAllowList)),
        }
    }

    const fn provider_hosts(&self) -> &'static [&'static str] {
        match self.provider {
            Provider::Claude => &CLAUDE_HOSTS,
            Provider::Codex => &CODEX_HOSTS,
        }
    }

    fn is_open(&self, class: EgressClass) -> bool {
        self.classes.contains(&class)
    }
}

/// Returns whether `name` is a `docs` domain or a host below one.
fn in_docs(name: &str) -> bool {
    DOCS_DOMAINS.iter().any(|domain| {
        name.strip_suffix(domain)
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
}

const fn open(class: EgressClass, rule: RuleId) -> (HostClass, Verdict) {
    (HostClass::Open(class), Verdict::Allow(rule))
}

fn closed(class: EgressClass, name: &str, why: &str) -> Result<(HostClass, Verdict), RefusalError> {
    let refusal = Refusal::new(
        RuleId::EgressDefaultDeny,
        format!("host class {name} {why}"),
    )?;
    Ok((HostClass::Open(class), Verdict::Deny(refusal)))
}

/// Returns the refusal of a request that does not parse or whose host
/// does not canonicalise, recorded under `host` as requested.
///
/// # Errors
///
/// Returns a [`RefusalError`] when the malformed row names no remedy,
/// which it does.
pub fn malformed(host: &str, port: Option<u16>) -> Result<EgressDecision, RefusalError> {
    let refusal = Refusal::new(
        RuleId::EgressMalformed,
        "the request is not a CONNECT to a host:port whose host canonicalises",
    )?;
    Ok(EgressDecision {
        host: host.escape_default().to_string(),
        port,
        target_class: None,
        verdict: Verdict::Deny(refusal),
    })
}
