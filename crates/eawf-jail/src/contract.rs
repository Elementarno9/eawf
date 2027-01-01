//! The jail contract: the part of a worker's first message that says what
//! the jail and the proxy of its Run let it do.

use crate::Backend;
use crate::activity::EgressClass;
use crate::policy::{JailPolicy, Profile};
use crate::provider::Provider;
use crate::proxy::host::Host;
use crate::proxy::rules::RESEARCH_QUOTA;

/// Renders the "Jail contract" section of a worker's first message, so that
/// the agent reads a refusal as a limit and not as a fault to repair.
///
/// `policy` is the one the Run's jail and proxy are built from. `backend`
/// names the operating system and `provider` the agent. `granted` holds the
/// host patterns the settings open to the Run, and `git_remote` the hosts of
/// the repository's `origin`, which no Run reaches.
///
/// Returns the section as markdown that ends with a newline. It names no
/// absolute path.
#[must_use]
pub fn render(
    policy: &JailPolicy,
    backend: Backend,
    provider: Provider,
    granted: &[&str],
    git_remote: &[Host],
) -> String {
    let temp = match backend {
        Backend::Bwrap | Backend::Seatbelt => "TMPDIR",
        Backend::Mxc => "TEMP",
    };
    let mut lines = vec![
        format!(
            "- You can write in your working folder, in your home folder, in the temporary folder that `{temp}` names and in the caches of your build tools. Everything else is read-only or hidden."
        ),
        "- The main checkout of the repository and its `.git` folder are read-only. Commands that only read, such as `git status`, `git diff` and `git log`, work. Do not add, commit, stash, tag, branch, merge, rebase, fetch, pull or push. Only the hub commits.".to_owned(),
    ];
    lines.extend(network(policy, granted, git_remote));
    lines.push(
        "- A refusal is final. Do not repeat the call and do not look for a way around it. For a refused host, use a host in an open class, or name the host and its purpose in your report. Name in your report everything that you could not do."
            .to_owned(),
    );
    let read_only = match backend {
        Backend::Bwrap => "Read-only file system",
        Backend::Seatbelt => "Operation not permitted",
        Backend::Mxc => "Access is denied",
    };
    lines.push(format!(
        "- These messages come from these limits and are no fault to repair: \"{read_only}\" for a path that you cannot write, \"Could not resolve host\" for a program that does not use the proxy, and \"CONNECT tunnel failed, response 403\" for a refused host."
    ));
    lines.extend(shell(backend, provider).iter().map(|&line| line.to_owned()));
    format!(
        "## Jail contract\n\nYou work inside a jail. The operating system and the hub enforce these limits.\n\n{}\n",
        lines.join("\n")
    )
}

/// The lines about the shell and about what the jail leaves open, for a
/// system where they are not what the agent expects.
const fn shell(backend: Backend, provider: Provider) -> &'static [&'static str] {
    match (backend, provider) {
        (Backend::Bwrap | Backend::Seatbelt, _) => &[],
        (Backend::Mxc, Provider::Claude) => &[
            "- Your shell is the PowerShell tool. There is no Bash tool and no Monitor tool. To delete or list files, use git or node, not `Remove-Item` or `dir`.",
            WINDOWS_OPEN,
        ],
        (Backend::Mxc, Provider::Codex) => &[
            "- Your commands run through cmd or PowerShell.",
            WINDOWS_OPEN,
        ],
    }
}

/// What the Windows jail does not hide.
const WINDOWS_OPEN: &str = "- This jail does not hide the screen or the user's environment variables in the registry (`HKCU\\Environment`). Do not capture the screen and do not read those variables.";

/// The lines about the network: the classes of hosts that are open to the
/// Run, those a reviewer decides and those that are refused, as the proxy
/// decides them.
fn network(policy: &JailPolicy, granted: &[&str], git_remote: &[Host]) -> Vec<String> {
    const REGISTRIES: &str = "the Python, npm and Rust package registries";
    let mut open = Vec::new();
    let mut reviewed = None;
    let mut rest = "every other host";
    for class in policy.net.egress_classes {
        match (class, policy.profile) {
            (EgressClass::Provider, _) => open.push("the service of your own model".to_owned()),
            (EgressClass::Registry, Profile::Strict) => reviewed = Some(REGISTRIES),
            (EgressClass::Registry, Profile::Standard | Profile::Trusting) => {
                open.push(REGISTRIES.to_owned());
            }
            (EgressClass::Docs | EgressClass::Web, Profile::Strict) => {}
            (EgressClass::Docs, Profile::Standard | Profile::Trusting) => {
                open.push("well-known documentation sites, such as `docs.rs`".to_owned());
            }
            (EgressClass::Granted, _) => {
                if !granted.is_empty() {
                    let hosts: Vec<String> =
                        granted.iter().map(|host| format!("`{host}`")).collect();
                    open.push(format!(
                        "the hosts that the settings open: {}",
                        hosts.join(", ")
                    ));
                }
            }
            (EgressClass::Web, Profile::Standard) => {
                open.push(format!(
                    "the first {RESEARCH_QUOTA} other public domains that you connect to"
                ));
                reviewed = Some("each further public domain");
                rest = "every local or private address";
            }
            (EgressClass::Web, Profile::Trusting) => {
                open.push("every other public host".to_owned());
                rest = "every local or private address";
            }
        }
    }
    let mut lines = vec![format!(
        "- You reach the network only through the proxy that `HTTPS_PROXY` names. The open classes of hosts are: {}.",
        open.join("; ")
    )];
    if let Some(reviewed) = reviewed {
        lines.push(format!(
            "- A reviewer (another agent) decides on {reviewed}. Such a connection waits until the reviewer allows or refuses it."
        ));
    }
    lines.push(format!("- The proxy refuses {rest}."));
    if !git_remote.is_empty() {
        let hosts: Vec<String> = git_remote.iter().map(|host| format!("`{host}`")).collect();
        lines.push(format!(
            "- The proxy always refuses {}, because only the hub contacts the remote repository.",
            hosts.join(" and ")
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use eawf_hook::rules::RuleId;
    use eawf_model::run::RunBinding;

    use super::render;
    use crate::Backend;
    use crate::activity::Activity;
    use crate::policy::{JailPolicy, Profile};
    use crate::provider::Provider;
    use crate::proxy::host::Host;

    const BACKENDS: [Backend; 3] = [Backend::Bwrap, Backend::Seatbelt, Backend::Mxc];
    const PROVIDERS: [Provider; 2] = [Provider::Claude, Provider::Codex];

    /// The contract of an implementing Run under the standard profile.
    fn on(backend: Backend, provider: Provider) -> String {
        let policy =
            JailPolicy::compile(Profile::Standard, Activity::Implement, &RunBinding::Helper);
        render(&policy, backend, provider, &[], &[])
    }

    /// The contract of a Run of `activity` under `profile`, with the hosts
    /// `granted` and `origin`.
    fn of(profile: Profile, activity: Activity, granted: &[&str], origin: &[&str]) -> String {
        let policy = JailPolicy::compile(profile, activity, &RunBinding::Helper);
        let origin: Vec<Host> = origin.iter().filter_map(|host| Host::parse(host)).collect();
        render(&policy, Backend::Bwrap, Provider::Claude, granted, &origin)
    }

    #[test]
    fn jail_contract_describes_the_shell_and_the_open_limits_of_windows_only() {
        for provider in PROVIDERS {
            let windows = on(Backend::Mxc, provider);
            assert!(
                windows.contains("does not hide the screen"),
                "{provider:?}: {windows}"
            );
            assert!(windows.contains("`TEMP`"), "{windows}");
            for backend in [Backend::Bwrap, Backend::Seatbelt] {
                let contract = on(backend, provider);
                for part in ["PowerShell", "does not hide", "`TEMP`"] {
                    assert!(!contract.contains(part), "{backend:?}: {contract}");
                }
                assert!(contract.contains("`TMPDIR`"), "{backend:?}: {contract}");
            }
        }
        assert!(on(Backend::Mxc, Provider::Claude).contains("the PowerShell tool"));
        assert!(on(Backend::Mxc, Provider::Codex).contains("cmd or PowerShell"));
    }

    #[test]
    fn jail_contract_names_no_tool_to_ask_for_more_and_no_absolute_path() {
        for backend in BACKENDS {
            for provider in PROVIDERS {
                let contract = on(backend, provider);
                assert!(!contract.contains("_request"), "{contract}");
                let absolute = contract
                    .split(|c: char| c.is_whitespace() || "\"'`(),;".contains(c))
                    .find(|word| word.starts_with('/') || word.contains(":\\"));
                assert_eq!(absolute, None, "{contract}");
            }
        }
    }

    #[test]
    fn jail_contract_gives_the_remedy_of_a_refused_host() -> Result<(), &'static str> {
        let remedy = RuleId::EgressDefaultDeny.row().remedy.ok_or("no remedy")?;
        for backend in BACKENDS {
            let contract = on(backend, Provider::Claude);
            assert!(contract.contains(remedy), "{remedy}: {contract}");
        }
        Ok(())
    }

    #[test]
    fn jail_contract_names_the_open_hosts_and_the_refused_remote() {
        let contract = of(
            Profile::Standard,
            Activity::Implement,
            &["example.org", "*.example.net"],
            &["git.example"],
        );
        for part in [
            "the service of your own model; the Python, npm and Rust package registries; the hosts that the settings open: `example.org`, `*.example.net`.",
            "The proxy refuses every other host.",
            "The proxy always refuses `git.example`",
            "A refusal is final.",
            "Only the hub commits.",
        ] {
            assert!(contract.contains(part), "{part} is not in: {contract}");
        }
        assert!(!contract.contains("reviewer"), "{contract}");
    }

    #[test]
    fn jail_contract_of_a_strict_run_leaves_the_registries_to_a_reviewer() {
        let strict = of(Profile::Strict, Activity::Implement, &[], &[]);
        assert!(
            strict.contains("The open classes of hosts are: the service of your own model.\n"),
            "{strict}"
        );
        assert!(
            strict.contains("A reviewer (another agent) decides on the Python, npm and Rust"),
            "{strict}"
        );
        assert!(!strict.contains("remote repository"), "{strict}");
        let closed = of(Profile::Strict, Activity::Research, &[], &[]);
        assert!(!closed.contains("documentation"), "{closed}");
        assert!(closed.contains("refuses every other host."), "{closed}");
    }

    #[test]
    fn jail_contract_of_a_research_run_opens_the_web_as_its_profile_does() {
        let standard = of(Profile::Standard, Activity::Research, &[], &[]);
        for part in [
            "documentation sites",
            "the first 20 other public domains",
            "decides on each further public domain",
            "refuses every local or private address.",
        ] {
            assert!(standard.contains(part), "{part} is not in: {standard}");
        }
        let trusting = of(Profile::Trusting, Activity::Research, &[], &[]);
        assert!(trusting.contains("every other public host"), "{trusting}");
        assert!(!trusting.contains("reviewer"), "{trusting}");
    }
}
