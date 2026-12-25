//! Serving one Run's egress proxy: the Run's own rules, the hosts the
//! operator granted it and its research quota. On Linux it listens at the
//! Unix socket in the Run home the relay inside the jail connects to, on
//! macOS and Windows on a loopback port the jailed programs connect to.

use std::io;
use std::path::Path;
use std::sync::Arc;

use eawf_config::model::HostPattern;
use eawf_jail::policy::JailPolicy;
use eawf_jail::provider::Provider;
use eawf_jail::proxy::host::Host;
use eawf_jail::proxy::rules::{EgressRules, Grants, ResearchQuota};
use eawf_jail::proxy::server::{DecisionSink, Dial, Proxy, ProxyHandle, RunEgress, system_resolve};

/// What a Run's proxy decides with besides its policy, read from the
/// repository when the Run is dispatched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Egress {
    /// The host of the repository's `origin`, which only the hub reaches;
    /// `None` when `origin` is absent or names no remote host.
    pub git_remote: Option<Host>,
    /// The host patterns of the effective `network.allow.run`.
    pub granted: Vec<HostPattern>,
}

/// Binds the proxy of a Run at `socket`, or on macOS and Windows at a
/// loopback port the system assigns, and serves it until the returned
/// handle stops: the rules of `policy` for a Run driving `provider`, the
/// grants and `origin` host of `egress`, a research quota of the Run's
/// own, every decision recorded through `sink`, and allowed tunnels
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
) -> io::Result<ProxyHandle> {
    // A hub that stopped while the Run lived left its socket behind, and a
    // resumed Run keeps its Run home; nothing serves that socket now.
    if let Err(error) = std::fs::remove_file(socket)
        && error.kind() != io::ErrorKind::NotFound
    {
        return Err(error);
    }
    Proxy::bind(socket)?.serve(RunEgress {
        rules: EgressRules::new(policy, provider, egress.git_remote.clone()),
        grants: Arc::new(AllowRun(egress.granted.clone())),
        quota: Arc::new(ResearchQuota::default()),
        sink,
        dial: Dial::System(system_resolve),
    })
}

/// The grants of `network.allow.run`: each pattern grants its host on
/// every port.
struct AllowRun(Vec<HostPattern>);

impl Grants for AllowRun {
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
