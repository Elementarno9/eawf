//! The jail environment, built from an allow-list and never inherited.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;

use eawf_model::keys::RunKey;

use crate::credential::{Credential, Provider};

/// The hub's own process environment, read by name only.
pub type HubEnv = BTreeMap<OsString, OsString>;

/// The address every proxy variable names: the in-jail relay's listener,
/// which forwards to the Run's own proxy endpoint.
pub const PROXY_URL: &str = "http://127.0.0.1:3128";

/// The variables copied from the hub's environment for every provider.
const PASSED: [&str; 4] = ["TERM", "LANG", "USER", "LOGNAME"];

/// The values the hub sets for one Run, as the jailed process sees them.
#[derive(Debug, Clone, Copy)]
pub struct RunEnv<'a> {
    /// The Run, named by `EAWF_RUN`.
    pub run: &'a RunKey,
    /// The Run's provider credential: it picks the provider family passed
    /// through and the provider home variable.
    pub credential: &'a Credential,
    /// The private home: `HOME`, the provider home and the folder of the
    /// Run-private git configuration.
    pub home: &'a Path,
    /// The private temporary folder, `TMPDIR`.
    pub tmp: &'a Path,
    /// The pinned `PATH`, already joined.
    pub path: &'a OsStr,
    /// The per-repository toolchain cache holding `cargo/`, `npm/` and
    /// `uv/`.
    pub toolchain_cache: &'a Path,
}

/// Returns the whole environment of a jailed Run: the allow-listed names
/// of `hub` (`TERM`, `LANG`, `LC_*`, `USER`, `LOGNAME` and the Run's own
/// provider family only: `CLAUDE_CODE_OAUTH_TOKEN` and `ANTHROPIC_*` for
/// Claude, `OPENAI_*` for Codex, neither for [`Credential::None`]) and the
/// values the hub sets from `run`. A Run on the provider's plan login gets
/// no key or token that would replace that login, except
/// `ANTHROPIC_API_KEY`, with which the hub refuses to launch it.
/// No other variable of `hub` reaches the Run, whatever its name.
#[must_use]
pub fn jail_env(hub: &HubEnv, run: &RunEnv<'_>) -> BTreeMap<OsString, OsString> {
    let provider = run.credential.provider();
    let mut env: BTreeMap<OsString, OsString> = hub
        .iter()
        .filter(|(name, _)| {
            name.to_str()
                .is_some_and(|name| is_passed(name, run.credential))
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let home = run.home.as_os_str();
    let proxy = OsStr::new(PROXY_URL);
    let set: [(&str, OsString); 13] = [
        ("HOME", home.to_owned()),
        ("PATH", run.path.to_owned()),
        ("TMPDIR", run.tmp.as_os_str().to_owned()),
        ("HTTPS_PROXY", proxy.to_owned()),
        ("HTTP_PROXY", proxy.to_owned()),
        ("ALL_PROXY", proxy.to_owned()),
        ("NO_PROXY", OsString::new()),
        ("GIT_TERMINAL_PROMPT", OsString::from("0")),
        ("EAWF_RUN", OsString::from(run.run.as_str())),
        (
            "GIT_CONFIG_GLOBAL",
            run.home.join(".gitconfig").into_os_string(),
        ),
        (
            "CARGO_HOME",
            run.toolchain_cache.join("cargo").into_os_string(),
        ),
        (
            "UV_CACHE_DIR",
            run.toolchain_cache.join("uv").into_os_string(),
        ),
        (
            "npm_config_cache",
            run.toolchain_cache.join("npm").into_os_string(),
        ),
    ];
    env.extend(set.map(|(name, value)| (OsString::from(name), value)));
    let provider_home = match provider {
        Some(Provider::Claude) => Some("CLAUDE_CONFIG_DIR"),
        Some(Provider::Codex) => Some("CODEX_HOME"),
        None => None,
    };
    if let Some(name) = provider_home {
        env.insert(OsString::from(name), home.to_owned());
    }
    if provider == Some(Provider::Claude) {
        // A Run keeps no memory of its own between sessions.
        env.insert(
            OsString::from("CLAUDE_CODE_DISABLE_AUTO_MEMORY"),
            OsString::from("1"),
        );
    }
    if let Credential::Claude { folder, .. } = run.credential {
        // Claude Code reads the stored login from the operator's folder in
        // place, and every other configuration read from the private home.
        env.insert(
            OsString::from("CLAUDE_SECURESTORAGE_CONFIG_DIR"),
            folder.as_os_str().to_owned(),
        );
    }
    env
}

/// Whether the hub's variable `name` passes into a Run on `credential`,
/// or into a jail that holds none. Names are matched exactly, so `lc_all`
/// is not `LC_ALL`.
fn is_passed(name: &str, credential: &Credential) -> bool {
    PASSED.contains(&name)
        || name.starts_with("LC_")
        || match credential {
            Credential::ApiKey(Provider::Claude) => is_claude(name),
            // Claude Code sends this token in place of the plan login, and
            // reports no key for it.
            Credential::Claude { .. } => is_claude(name) && name != "ANTHROPIC_AUTH_TOKEN",
            Credential::ApiKey(Provider::Codex) => name.starts_with("OPENAI_"),
            // All that Codex reads on the plan login. Every other name is of
            // another login or unused, and Codex hands it to its commands.
            Credential::Codex { .. } => ["OPENAI_ORGANIZATION", "OPENAI_PROJECT"].contains(&name),
            Credential::None => false,
        }
}

/// Whether `name` is a variable of the Claude family.
fn is_claude(name: &str) -> bool {
    name == "CLAUDE_CODE_OAUTH_TOKEN" || name.starts_with("ANTHROPIC_")
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::ffi::{OsStr, OsString};
    use std::path::{Path, PathBuf};

    use eawf_model::keys::RunKey;

    use super::{HubEnv, PROXY_URL, RunEnv, jail_env};
    use crate::credential::{Credential, Provider};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// A hub environment holding every allow-listed name and a sample of
    /// the names that must never reach a Run.
    fn parent() -> HubEnv {
        [
            "TERM",
            "LANG",
            "LC_ALL",
            "LC_CTYPE",
            "USER",
            "LOGNAME",
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "ANTHROPIC_BASE_URL",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "OPENAI_IDENTITY_TOKEN_FILE",
            "OPENAI_ORGANIZATION",
            "OPENAI_PROJECT",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "AWS_ACCESS_KEY_ID",
            "SSH_AUTH_SOCK",
            "KUBECONFIG",
            "DOCKER_HOST",
            "DBUS_SESSION_BUS_ADDRESS",
            "XDG_RUNTIME_DIR",
            "CLAUDE_CODE_GIT_BASH_PATH",
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "EAWF_HOME",
            "EAWF_RUN",
            "EAWF_ROOT",
            "HOME",
            "PATH",
            "TMPDIR",
            "HTTPS_PROXY",
            "LD_PRELOAD",
            "lc_all",
        ]
        .into_iter()
        .map(|name| (OsString::from(name), OsString::from("parent")))
        .collect()
    }

    fn render(
        credential: &Credential,
    ) -> Result<Vec<(String, String)>, Box<dyn std::error::Error>> {
        let run: RunKey = "RUN-00000007".parse()?;
        let env = jail_env(
            &parent(),
            &RunEnv {
                run: &run,
                credential,
                home: Path::new("home"),
                tmp: Path::new("tmp"),
                path: OsStr::new("pinned"),
                toolchain_cache: Path::new("cache"),
            },
        );
        env.into_iter()
            .map(|(name, value)| {
                Ok((
                    name.into_string().map_err(|_| "name is not UTF-8")?,
                    value.into_string().map_err(|_| "value is not UTF-8")?,
                ))
            })
            .collect()
    }

    fn names(env: &[(String, String)]) -> BTreeSet<&str> {
        env.iter().map(|(name, _)| name.as_str()).collect()
    }

    /// The names set by the hub for every Run, the provider home aside.
    const SET: [&str; 13] = [
        "HOME",
        "PATH",
        "TMPDIR",
        "HTTPS_PROXY",
        "HTTP_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
        "GIT_CONFIG_GLOBAL",
        "GIT_TERMINAL_PROMPT",
        "CARGO_HOME",
        "UV_CACHE_DIR",
        "npm_config_cache",
        "EAWF_RUN",
    ];

    fn expected(extra: &[&'static str]) -> BTreeSet<&'static str> {
        SET.iter()
            .chain(&["TERM", "LANG", "LC_ALL", "LC_CTYPE", "USER", "LOGNAME"])
            .chain(extra)
            .copied()
            .collect()
    }

    #[test]
    fn env_allow_list_exact_for_a_claude_subscription_run() -> TestResult {
        let credential = Credential::Claude {
            folder: PathBuf::from("operator-claude"),
            file: PathBuf::from("operator-claude/.credentials.json"),
        };
        let env = render(&credential)?;
        assert_eq!(
            names(&env),
            expected(&[
                "CLAUDE_CODE_OAUTH_TOKEN",
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_BASE_URL",
                "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
                "CLAUDE_CONFIG_DIR",
                "CLAUDE_SECURESTORAGE_CONFIG_DIR",
            ])
        );
        let value = |name: &str| env.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
        assert_eq!(value("CLAUDE_CONFIG_DIR"), Some("home"));
        assert_eq!(
            value("CLAUDE_SECURESTORAGE_CONFIG_DIR"),
            Some("operator-claude")
        );
        Ok(())
    }

    #[test]
    fn env_allow_list_exact_for_a_codex_plan_run_passes_no_key_and_no_claude_variable() -> TestResult
    {
        let credential = Credential::Codex {
            file: PathBuf::from("operator-codex/auth.json"),
        };
        assert_eq!(
            names(&render(&credential)?),
            expected(&["OPENAI_ORGANIZATION", "OPENAI_PROJECT", "CODEX_HOME"])
        );
        Ok(())
    }

    #[test]
    fn env_allow_list_exact_for_a_codex_api_key_run_passes_every_openai_variable() -> TestResult {
        assert_eq!(
            names(&render(&Credential::ApiKey(Provider::Codex))?),
            expected(&[
                "OPENAI_API_KEY",
                "OPENAI_BASE_URL",
                "OPENAI_IDENTITY_TOKEN_FILE",
                "OPENAI_ORGANIZATION",
                "OPENAI_PROJECT",
                "CODEX_HOME",
            ])
        );
        Ok(())
    }

    #[test]
    fn env_allow_list_exact_for_an_api_key_run_sets_no_secure_storage() -> TestResult {
        let env = render(&Credential::ApiKey(Provider::Claude))?;
        assert_eq!(
            names(&env),
            expected(&[
                "CLAUDE_CODE_OAUTH_TOKEN",
                "ANTHROPIC_API_KEY",
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_BASE_URL",
                "CLAUDE_CODE_DISABLE_AUTO_MEMORY",
                "CLAUDE_CONFIG_DIR",
            ])
        );
        Ok(())
    }

    #[test]
    fn no_credential_env_passes_and_sets_no_provider_variable() -> TestResult {
        // `parent` holds a variable of each provider family.
        assert_eq!(names(&render(&Credential::None)?), expected(&[]));
        Ok(())
    }

    #[test]
    fn jail_env_disables_claude_auto_memory() -> TestResult {
        let value = |credential: &Credential| -> Result<_, Box<dyn std::error::Error>> {
            Ok(render(credential)?
                .into_iter()
                .find(|(name, _)| name == "CLAUDE_CODE_DISABLE_AUTO_MEMORY")
                .map(|(_, value)| value))
        };
        let subscription = Credential::Claude {
            folder: PathBuf::from("operator-claude"),
            file: PathBuf::from("operator-claude/.credentials.json"),
        };
        for claude in [subscription, Credential::ApiKey(Provider::Claude)] {
            assert_eq!(value(&claude)?.as_deref(), Some("1"), "{claude:?}");
        }
        let subscription = Credential::Codex {
            file: PathBuf::from("operator-codex/auth.json"),
        };
        for codex in [subscription, Credential::ApiKey(Provider::Codex)] {
            assert_eq!(value(&codex)?, None, "{codex:?}");
        }
        Ok(())
    }

    #[test]
    fn env_allow_list_exact_drops_credentials_and_every_other_eawf_variable() -> TestResult {
        for credential in [
            Credential::ApiKey(Provider::Claude),
            Credential::ApiKey(Provider::Codex),
        ] {
            let env = render(&credential)?;
            for (name, _) in &env {
                for prefix in ["GH_", "GITHUB_", "AWS_", "SSH_", "XDG_", "DBUS_", "LD_"] {
                    assert!(!name.starts_with(prefix), "{name}");
                }
                assert!(!name.starts_with("EAWF_") || name == "EAWF_RUN", "{name}");
            }
            for name in [
                "KUBECONFIG",
                "DOCKER_HOST",
                "CLAUDE_CODE_GIT_BASH_PATH",
                "lc_all",
            ] {
                assert!(!names(&env).contains(name), "{name}");
            }
        }
        Ok(())
    }

    #[test]
    fn env_allow_list_exact_sets_the_hub_values_over_the_parent_ones() -> TestResult {
        let env = render(&Credential::ApiKey(Provider::Codex))?;
        let value = |name: &str| env.iter().find(|(n, _)| n == name).map(|(_, v)| v.clone());
        let joined = |rel: &str| Some(Path::new("cache").join(rel).display().to_string());
        assert_eq!(value("EAWF_RUN").as_deref(), Some("RUN-00000007"));
        assert_eq!(value("HOME").as_deref(), Some("home"));
        assert_eq!(value("CODEX_HOME").as_deref(), Some("home"));
        assert_eq!(value("PATH").as_deref(), Some("pinned"));
        assert_eq!(value("TMPDIR").as_deref(), Some("tmp"));
        for proxy in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
            assert_eq!(value(proxy).as_deref(), Some(PROXY_URL), "{proxy}");
        }
        assert_eq!(value("NO_PROXY").as_deref(), Some(""));
        assert_eq!(value("GIT_TERMINAL_PROMPT").as_deref(), Some("0"));
        assert_eq!(
            value("GIT_CONFIG_GLOBAL"),
            Some(Path::new("home").join(".gitconfig").display().to_string())
        );
        assert_eq!(value("CARGO_HOME"), joined("cargo"));
        assert_eq!(value("npm_config_cache"), joined("npm"));
        assert_eq!(value("UV_CACHE_DIR"), joined("uv"));
        // A passed name keeps the parent's value.
        assert_eq!(value("TERM").as_deref(), Some("parent"));
        Ok(())
    }

    #[test]
    fn env_allow_list_exact_of_an_empty_parent_is_the_hub_values_only() -> TestResult {
        let run: RunKey = "RUN-00000001".parse()?;
        let credential = Credential::ApiKey(Provider::Codex);
        let env = jail_env(
            &HubEnv::new(),
            &RunEnv {
                run: &run,
                credential: &credential,
                home: Path::new("home"),
                tmp: Path::new("tmp"),
                path: OsStr::new("pinned"),
                toolchain_cache: Path::new("cache"),
            },
        );
        let names: BTreeSet<_> = env.keys().filter_map(|name| name.to_str()).collect();
        let mut want: BTreeSet<_> = SET.into_iter().collect();
        want.insert("CODEX_HOME");
        assert_eq!(names, want);
        Ok(())
    }
}
