//! The sandbox settings each provider's worker launch merges, so the
//! provider's own sandbox stays off inside the jail.

use serde::Serialize;

use crate::Backend;

/// The provider whose agent a worker Run drives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provider {
    /// Claude Code, driven through the Claude Agent SDK.
    Claude,
    /// Codex, driven over its app-server.
    Codex,
}

/// The jail's part of a Claude worker's launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaudeSettings {
    /// The Agent SDK options the launch merges into its own.
    pub options: ClaudeOptions,
    /// The built-in tools the launch adds to the SDK `tools` option.
    pub tools_added: &'static [&'static str],
    /// The built-in tools the launch leaves out of the SDK `tools` option.
    pub tools_omitted: &'static [&'static str],
}

/// The Agent SDK options that keep Claude Code's own sandbox and every
/// ambient setting out of a jailed Run, in the SDK's field names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeOptions {
    /// Claude Code's own sandbox, off: a second sandbox inside the jail
    /// fails to start, and the jail already confines the Run.
    pub sandbox: ClaudeSandbox,
    /// Empty, so no user, project or local settings file, hook or
    /// `CLAUDE.md` reaches the Run.
    pub setting_sources: &'static [&'static str],
    /// True, so only the MCP servers the launch names start, never a
    /// `.mcp.json` server or a claude.ai connector.
    pub strict_mcp_config: bool,
}

/// The `sandbox` option of the Agent SDK.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ClaudeSandbox {
    /// Whether Claude Code starts its own sandbox.
    pub enabled: bool,
}

/// Returns the jail's part of a Claude worker's launch on `backend`'s
/// operating system. On Windows the shell is the PowerShell tool: Git
/// Bash, which the Bash and Monitor tools need, cannot start inside the
/// container.
#[must_use]
pub const fn claude_settings(backend: Backend) -> ClaudeSettings {
    let (tools_added, tools_omitted): (&[&str], &[&str]) = match backend {
        Backend::Bwrap | Backend::Seatbelt => (&[], &[]),
        Backend::Mxc => (&["PowerShell"], &["Bash", "Monitor"]),
    };
    ClaudeSettings {
        options: ClaudeOptions {
            sandbox: ClaudeSandbox { enabled: false },
            setting_sources: &[],
            strict_mcp_config: true,
        },
        tools_added,
        tools_omitted,
    }
}

/// The jail's part of a Codex worker's `thread/start` and `turn/start`
/// parameters, in the app-server's field names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexSettings {
    /// The sandbox Codex assumes around its commands.
    pub sandbox_policy: CodexSandboxPolicy,
}

/// The Codex `sandboxPolicy` the jail sets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum CodexSandboxPolicy {
    /// Codex starts no sandbox of its own and trusts the one around it,
    /// which is the jail.
    ExternalSandbox {
        /// Whether commands may use the network; the jail's egress proxy
        /// decides which hosts they reach.
        #[serde(rename = "networkAccess")]
        network_access: NetworkAccess,
    },
}

/// The `networkAccess` field of an external sandbox policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NetworkAccess {
    /// Commands may open connections.
    Enabled,
}

/// The jail's part of every Codex worker's launch, the same on every
/// operating system.
pub const CODEX_SETTINGS: CodexSettings = CodexSettings {
    sandbox_policy: CodexSandboxPolicy::ExternalSandbox {
        network_access: NetworkAccess::Enabled,
    },
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{CODEX_SETTINGS, claude_settings};
    use crate::Backend;

    const ALL_BACKENDS: [Backend; 3] = [Backend::Bwrap, Backend::Seatbelt, Backend::Mxc];

    #[test]
    fn jail_provider_settings_turn_the_claude_sandbox_and_ambient_settings_off()
    -> Result<(), serde_json::Error> {
        for backend in ALL_BACKENDS {
            let options = serde_json::to_value(claude_settings(backend).options)?;
            assert_eq!(
                options,
                json!({
                    "sandbox": {"enabled": false},
                    "settingSources": [],
                    "strictMcpConfig": true,
                }),
                "{backend:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn jail_provider_settings_give_claude_the_powershell_tool_on_windows_only() {
        let windows = claude_settings(Backend::Mxc);
        assert_eq!(windows.tools_added, ["PowerShell"]);
        assert_eq!(windows.tools_omitted, ["Bash", "Monitor"]);
        for backend in [Backend::Bwrap, Backend::Seatbelt] {
            let settings = claude_settings(backend);
            assert!(settings.tools_added.is_empty(), "{backend:?}");
            assert!(settings.tools_omitted.is_empty(), "{backend:?}");
        }
    }

    #[test]
    fn jail_provider_settings_put_codex_in_an_external_sandbox_with_network()
    -> Result<(), serde_json::Error> {
        assert_eq!(
            serde_json::to_value(CODEX_SETTINGS)?,
            json!({
                "sandboxPolicy": {"type": "externalSandbox", "networkAccess": "enabled"},
            })
        );
        Ok(())
    }
}
