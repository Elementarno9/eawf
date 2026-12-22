//! The jail contract section of a worker's prompt: the shell of its
//! platform and provider, and the limits of its platform.

use std::path::Path;

use crate::Backend;
use crate::activity::EgressClass;
use crate::policy::JailPolicy;
use crate::provider::Provider;

/// Renders the fixed "Jail contract" section every worker prompt carries,
/// so the agent can read a refusal's opaque system text as a jail limit
/// and not as a fault to retry.
///
/// `policy` gives the open host classes. `backend` names the operating
/// system and `provider` the agent; together they pick the shell line and
/// the limits the jail does not close there. `workspace` is the Run's
/// workspace and `run_temp` its private temporary directory, as the worker
/// sees them; on Linux and macOS the section names `/tmp`, where the
/// worker finds that directory, so `run_temp` shows only on Windows.
///
/// Returns the section as markdown lines, each ended by a newline.
#[must_use]
pub fn render(
    policy: &JailPolicy,
    backend: Backend,
    provider: Provider,
    workspace: &Path,
    run_temp: &Path,
) -> String {
    let temp = match backend {
        Backend::Bwrap | Backend::Seatbelt => Path::new("/tmp"),
        Backend::Mxc => run_temp,
    };
    let classes: Vec<&str> = policy
        .net
        .egress_classes
        .iter()
        .map(|class| class_name(*class))
        .collect();
    let mut lines = vec![
        "## Jail contract".to_owned(),
        "You run inside a jail. These limits are enforced by the operating system and the hub."
            .to_owned(),
        format!(
            "- Writable: {}, your home directory, {}. Everything else is read-only or absent.",
            workspace.display(),
            temp.display()
        ),
    ];
    lines.extend(
        disclosed_limits(backend)
            .iter()
            .map(|&limit| limit.to_owned()),
    );
    lines.push(format!("- Shell: {}", shell_line(backend, provider)));
    lines.push(format!(
        "- Network: only through the proxy. Open host classes: {}. Other hosts are refused.",
        classes.join(", ")
    ));
    lines.extend(FIXED_LINES.iter().map(|&line| line.to_owned()));
    let mut section = lines.join("\n");
    section.push('\n');
    section
}

/// The lines after the network line, the same for every Run: how git
/// work reaches a commit, what each opaque refusal text means, and how to
/// ask for more.
const FIXED_LINES: [&str; 6] = [
    "- Git: read commands work. Do not add, commit, stash, branch, fetch or push. The hub commits the changed paths you list in your report.",
    "- \"Read-only file system\" means the path is outside your writable set.",
    "- \"Could not resolve host\" means a program bypassed the proxy. Use the proxy variables.",
    "- \"CONNECT tunnel failed, response 403\" means the host is not open for this Run.",
    "- To ask for a host, call egress_request {host, port, purpose}. To ask for one more read-only path, call path_request {path, purpose}.",
    "- A refusal carries rule_id, reason and remedy. Follow the remedy. Do not retry the same call.",
];

/// Returns the shell sentence for `provider`'s agent on `backend`'s
/// operating system. A Claude Run on Windows has no Bash or Monitor tool,
/// because Git Bash cannot start inside the container, and its PowerShell
/// cmdlets cannot list or delete files there.
const fn shell_line(backend: Backend, provider: Provider) -> &'static str {
    match (backend, provider) {
        (Backend::Bwrap | Backend::Seatbelt, Provider::Claude | Provider::Codex) => {
            "your shell tool runs bash."
        }
        (Backend::Mxc, Provider::Claude) => {
            "your shell is the PowerShell tool; there is no Bash and no Monitor tool. To delete or list files use git or node, not Remove-Item or dir."
        }
        (Backend::Mxc, Provider::Codex) => "commands run through cmd or PowerShell.",
    }
}

/// Returns the lines that name what the jail on `backend`'s operating
/// system leaves readable: on Windows a jailed process can read the
/// screen and the user-level environment variables, and no container
/// setting closes either. Linux and macOS leave nothing open.
const fn disclosed_limits(backend: Backend) -> &'static [&'static str] {
    match backend {
        Backend::Bwrap | Backend::Seatbelt => &[],
        Backend::Mxc => &[
            "- Not hidden on Windows: the screen is readable. Do not capture it.",
            "- Not hidden on Windows: the user-level environment variables under HKCU\\Environment are readable. Do not read them.",
        ],
    }
}

/// Returns the name the section gives a host class, its serialised name.
const fn class_name(class: EgressClass) -> &'static str {
    match class {
        EgressClass::Provider => "provider",
        EgressClass::Registry => "registry",
        EgressClass::Docs => "docs",
        EgressClass::Granted => "granted",
        EgressClass::Web => "web",
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use eawf_model::run::RunBinding;

    use super::{class_name, render};
    use crate::Backend;
    use crate::activity::Activity;
    use crate::policy::{JailPolicy, Profile};
    use crate::provider::Provider;

    const WINDOWS_CLAUDE_SHELL: &str = "- Shell: your shell is the PowerShell tool; there is no Bash and no Monitor tool. To delete or list files use git or node, not Remove-Item or dir.";
    const WINDOWS_CODEX_SHELL: &str = "- Shell: commands run through cmd or PowerShell.";
    const BASH_SHELL: &str = "- Shell: your shell tool runs bash.";
    const SCREEN_LIMIT: &str =
        "- Not hidden on Windows: the screen is readable. Do not capture it.";
    const USER_ENV_LIMIT: &str = "- Not hidden on Windows: the user-level environment variables under HKCU\\Environment are readable. Do not read them.";

    fn render_for(backend: Backend, provider: Provider) -> String {
        let policy =
            JailPolicy::compile(Profile::Standard, Activity::Implement, &RunBinding::Helper);
        render(
            &policy,
            backend,
            provider,
            Path::new("/workspace"),
            Path::new(r"C:\run\tmp"),
        )
    }

    fn lines(contract: &str) -> Vec<&str> {
        contract.lines().collect()
    }

    #[test]
    fn jail_contract_shell_line_of_claude_on_windows_is_the_powershell_tool() {
        let contract = render_for(Backend::Mxc, Provider::Claude);
        assert!(
            lines(&contract).contains(&WINDOWS_CLAUDE_SHELL),
            "{contract}"
        );
        assert!(!contract.contains("runs bash"), "{contract}");
    }

    #[test]
    fn jail_contract_shell_line_of_codex_on_windows_is_cmd_or_powershell() {
        let contract = render_for(Backend::Mxc, Provider::Codex);
        assert!(
            lines(&contract).contains(&WINDOWS_CODEX_SHELL),
            "{contract}"
        );
        assert!(!contract.contains("Bash"), "{contract}");
    }

    #[test]
    fn jail_contract_shell_line_on_linux_and_macos_is_bash() {
        for backend in [Backend::Bwrap, Backend::Seatbelt] {
            for provider in [Provider::Claude, Provider::Codex] {
                let contract = render_for(backend, provider);
                let shell: Vec<&str> = lines(&contract)
                    .into_iter()
                    .filter(|line| line.starts_with("- Shell: "))
                    .collect();
                assert_eq!(shell, [BASH_SHELL], "{backend:?} {provider:?}");
            }
        }
    }

    #[test]
    fn jail_contract_shell_line_comes_with_the_disclosed_limits_of_its_platform() {
        for provider in [Provider::Claude, Provider::Codex] {
            let contract = render_for(Backend::Mxc, provider);
            let all = lines(&contract);
            assert!(all.contains(&SCREEN_LIMIT), "{provider:?}: {contract}");
            assert!(all.contains(&USER_ENV_LIMIT), "{provider:?}: {contract}");
        }
        for backend in [Backend::Bwrap, Backend::Seatbelt] {
            for provider in [Provider::Claude, Provider::Codex] {
                let contract = render_for(backend, provider);
                assert!(
                    !contract.contains("Not hidden"),
                    "{backend:?} {provider:?}: {contract}"
                );
            }
        }
    }

    #[test]
    fn jail_contract_renders_the_fixed_section_for_a_linux_run() {
        let expected = "\
## Jail contract
You run inside a jail. These limits are enforced by the operating system and the hub.
- Writable: /workspace, your home directory, /tmp. Everything else is read-only or absent.
- Shell: your shell tool runs bash.
- Network: only through the proxy. Open host classes: provider, registry, granted. Other hosts are refused.
- Git: read commands work. Do not add, commit, stash, branch, fetch or push. The hub commits the changed paths you list in your report.
- \"Read-only file system\" means the path is outside your writable set.
- \"Could not resolve host\" means a program bypassed the proxy. Use the proxy variables.
- \"CONNECT tunnel failed, response 403\" means the host is not open for this Run.
- To ask for a host, call egress_request {host, port, purpose}. To ask for one more read-only path, call path_request {path, purpose}.
- A refusal carries rule_id, reason and remedy. Follow the remedy. Do not retry the same call.
";
        assert_eq!(render_for(Backend::Bwrap, Provider::Claude), expected);
    }

    #[test]
    fn jail_contract_names_the_run_temp_directory_on_windows_only() {
        let windows = render_for(Backend::Mxc, Provider::Codex);
        assert!(
            windows.contains(r"- Writable: /workspace, your home directory, C:\run\tmp. "),
            "{windows}"
        );
        let macos = render_for(Backend::Seatbelt, Provider::Codex);
        assert!(
            macos.contains("- Writable: /workspace, your home directory, /tmp. "),
            "{macos}"
        );
    }

    #[test]
    fn jail_contract_names_only_the_open_classes_of_the_policy() {
        let review = JailPolicy::compile(Profile::Standard, Activity::Review, &RunBinding::Helper);
        let contract = render(
            &review,
            Backend::Bwrap,
            Provider::Codex,
            Path::new("/workspace"),
            Path::new("/unused"),
        );
        assert!(
            contract.contains("Open host classes: provider. Other hosts are refused."),
            "{contract}"
        );
    }

    #[test]
    fn jail_contract_class_names_are_the_serialised_names() -> Result<(), serde_json::Error> {
        for class in Activity::Research.egress_classes() {
            assert_eq!(
                serde_json::to_value(class)?,
                serde_json::Value::from(class_name(*class)),
                "{class:?}"
            );
        }
        Ok(())
    }
}
