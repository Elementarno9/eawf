//! Serving the egress proxy of one Run, or of its gate: the rules, the
//! hosts the operator granted and the research quota. On Linux it listens
//! at the Unix socket the relay inside the jail connects to, on macOS and
//! Windows on a loopback port the jailed programs connect to.

use std::io;
use std::path::Path;
use std::sync::Arc;

use eawf_config::model::HostPattern;
use eawf_jail::policy::{JailPolicy, Profile};
use eawf_jail::provider::Provider;
use eawf_jail::proxy::host::Host;
use eawf_jail::proxy::rules::{EgressRules, Grants, ResearchQuota};
use eawf_jail::proxy::server::{
    DecisionSink, Dial, HostReview, Proxy, ProxyHandle, RunEgress, system_resolve,
};

/// What the proxies of a Run and of its gate decide with besides the
/// policy, read from the repository when the Run is dispatched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Egress {
    /// The hosts of the repository's `origin`, of its fetch and its push
    /// URLs, which only the hub reaches; none when `origin` is absent or
    /// names no remote host.
    pub git_remote: Vec<Host>,
    /// The host patterns of the effective `network.allow.run`.
    pub granted: Vec<HostPattern>,
    /// The host patterns of the effective `network.allow.gate`.
    pub gate_granted: Vec<HostPattern>,
}

/// Binds the proxy of a Run at `socket`, or on macOS and Windows at a
/// loopback port the system assigns, and serves it until the returned
/// handle stops: the rules of `policy` for a Run driving `provider`, the
/// grants and `origin` hosts of `egress`, a research quota of the Run's
/// own, every decision recorded through `sink`, the hosts a rule sends to
/// review decided by `review`, or refused with none, and allowed tunnels
/// dialled through the system resolver.
///
/// # Errors
///
/// Returns the error of binding the socket or of starting the proxy's
/// thread.
pub fn serve(
    socket: &Path,
    policy: &JailPolicy,
    provider: Provider,
    egress: &Egress,
    sink: Arc<dyn DecisionSink>,
    review: Option<Arc<dyn HostReview>>,
) -> io::Result<ProxyHandle> {
    let rules = EgressRules::new(policy, provider, egress.git_remote.clone());
    serve_rules(socket, rules, &egress.granted, sink, review)
}

/// Binds the proxy of a Run's gate, such as its pre-commit hook, at
/// `socket` and serves it as [`serve`] does, by a gate's rules under
/// `profile`: the package registries and the hosts of
/// `network.allow.gate` are open, no provider's hosts are, and the
/// `origin` hosts of `egress` are refused. A gate runs no agent, so it asks
/// no reviewer.
///
/// # Errors
///
/// As [`serve`].
pub fn serve_gate(
    socket: &Path,
    profile: Profile,
    egress: &Egress,
    sink: Arc<dyn DecisionSink>,
) -> io::Result<ProxyHandle> {
    let rules = EgressRules::gate(profile, egress.git_remote.clone());
    serve_rules(socket, rules, &egress.gate_granted, sink, None)
}

/// Binds a proxy at `socket` and serves `rules` with the grants `granted`
/// and the reviewer `review`.
fn serve_rules(
    socket: &Path,
    rules: EgressRules,
    granted: &[HostPattern],
    sink: Arc<dyn DecisionSink>,
    review: Option<Arc<dyn HostReview>>,
) -> io::Result<ProxyHandle> {
    // A hub that stopped while the Run lived left its socket behind, and a
    // resumed Run keeps its Run home; nothing serves that socket now.
    if let Err(error) = std::fs::remove_file(socket)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    Proxy::bind(socket)?.serve(RunEgress {
        rules,
        grants: Arc::new(Allowed(granted.to_vec())),
        quota: Arc::new(ResearchQuota::default()),
        sink,
        review,
        dial: Dial::System(system_resolve),
    })
}

/// The grants of `network.allow.run` or `network.allow.gate`: each pattern
/// grants its host on every port.
struct Allowed(Vec<HostPattern>);

impl Grants for Allowed {
    fn is_granted(&self, host: &Host, _port: u16) -> bool {
        let host = host.to_string();
        self.0
            .iter()
            .any(|pattern| pattern_matches(pattern.as_str(), &host))
    }
}

/// Whether the host pattern `pattern` names `host`: a host name names
/// itself, and `*.<domain>` names every host below the domain but not the
/// domain itself.
fn pattern_matches(pattern: &str, host: &str) -> bool {
    match pattern.strip_prefix("*.") {
        Some(domain) => host
            .strip_suffix(domain)
            .and_then(|rest| rest.strip_suffix('.'))
            .is_some_and(|label| !label.is_empty()),
        None => pattern == host,
    }
}

#[cfg(test)]
mod tests {
    use super::pattern_matches;

    /// Drops every decision: the tests read the replies.
    #[cfg(target_os = "linux")]
    struct Unrecorded;

    #[cfg(target_os = "linux")]
    impl super::DecisionSink for Unrecorded {
        fn record(
            &self,
            _decision: eawf_jail::proxy::rules::EgressDecision,
        ) -> Result<(), eawf_jail::proxy::server::NotRecorded> {
            Ok(())
        }
    }

    /// Serves a gate's proxy under `profile` for a repository whose `origin`
    /// is `origin.example`, which `network.allow.gate` grants as well, and
    /// returns the head of its reply to a `CONNECT` to `host`. Elsewhere than
    /// on Linux the proxy listens on a loopback port and no gate has a jail.
    #[cfg(target_os = "linux")]
    fn gate_reply(
        profile: super::Profile,
        host: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        use std::io::{Read as _, Write as _};

        let folder = tempfile::tempdir()?;
        let socket = folder.path().join("gate.sock");
        let egress = super::Egress {
            git_remote: super::Host::parse("origin.example").into_iter().collect(),
            granted: Vec::new(),
            gate_granted: vec!["origin.example".to_owned().try_into()?],
        };
        let sink = std::sync::Arc::new(Unrecorded);
        let _proxy = super::serve_gate(&socket, profile, &egress, sink)?;
        let mut client = std::os::unix::net::UnixStream::connect(&socket)?;
        write!(
            client,
            "CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n"
        )?;
        let mut head = Vec::new();
        let mut byte = [0_u8; 1];
        while !head.ends_with(b"\r\n\r\n") && client.read(&mut byte)? == 1 {
            head.push(byte[0]);
        }
        Ok(String::from_utf8(head)?)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_gate_proxy_refuses_the_origin_host_even_when_granted()
    -> Result<(), Box<dyn std::error::Error>> {
        let reply = gate_reply(super::Profile::Standard, "origin.example")?;
        assert!(
            reply.contains("X-Eawf-Denial: egress.git_remote "),
            "{reply}"
        );
        Ok(())
    }

    /// Only the refusal is asked for: an allowed registry would be dialled.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_gate_proxy_follows_the_profile_of_the_run() -> Result<(), Box<dyn std::error::Error>> {
        let reply = gate_reply(super::Profile::Strict, "index.crates.io")?;
        assert!(
            reply.contains("X-Eawf-Denial: egress.review_domain "),
            "{reply}"
        );
        Ok(())
    }

    #[test]
    fn egress_grant_patterns_name_their_host_or_the_hosts_below_a_domain() {
        assert!(pattern_matches("granted.example", "granted.example"));
        assert!(!pattern_matches("granted.example", "a.granted.example"));
        assert!(!pattern_matches("granted.example", "granted.example.org"));
        assert!(pattern_matches("*.granted.example", "a.granted.example"));
        assert!(pattern_matches("*.granted.example", "b.a.granted.example"));
        assert!(!pattern_matches("*.granted.example", "granted.example"));
        assert!(!pattern_matches("*.granted.example", "agranted.example"));
        assert!(!pattern_matches("*.granted.example", ".granted.example"));
    }
}
