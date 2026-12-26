//! The provider login files bound read-only into a Run's private home.
//!
//! eawf never opens, copies or parses a login file: the hub resolves its
//! path from its own environment, checks only that the path exists, and
//! the back end exposes that one file to the jail read-only. Only the
//! provider client inside the jail reads it.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::env::HubEnv;

/// The provider a worker Run signs in to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Provider {
    /// Claude Code.
    Claude,
    /// Codex.
    Codex,
}

/// The `accounts.<provider>.auth` setting of the Run's provider.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Login {
    /// The login the operator made with the provider's own program, kept
    /// in the provider's credential store.
    Subscription,
    /// An API key in the hub's environment, passed by name through the
    /// environment allow-list; no file is bound.
    ApiKey,
}

/// The credential a jail exposes: at most the one store of the Run's own
/// provider, so a Claude Run never sees the Codex file and the reverse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    /// No provider at all, for a jail that runs repository code and no
    /// agent, such as a gate's: it binds no store, passes no provider
    /// variable and names no provider home.
    None,
    /// An API key login of the provider; the jail binds no file.
    ApiKey(Provider),
    /// Claude under `subscription`: `file` is `.credentials.json` in the
    /// operator's Claude folder `folder`, bound read-only at its own path.
    Claude {
        /// The operator's Claude folder: `CLAUDE_CONFIG_DIR` of the hub's
        /// environment when set, else `~/.claude`.
        folder: PathBuf,
        /// `<folder>/.credentials.json`.
        file: PathBuf,
    },
    /// Codex under `subscription`: `file` is `auth.json` of the operator's
    /// `CODEX_HOME` (else `~/.codex`), bound read-only over
    /// `<private home>/auth.json`.
    Codex {
        /// `<CODEX_HOME>/auth.json`.
        file: PathBuf,
    },
}

/// Why a Run's credential did not resolve; no process starts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CredentialError {
    /// Under `subscription` the provider's credential store does not exist,
    /// so the provider is not signed in on this machine.
    #[error("login_missing: {}", login_missing_text(*provider))]
    LoginMissing {
        /// The provider whose store is missing.
        provider: Provider,
        /// The store path that does not exist.
        store: PathBuf,
    },
}

/// The operator-facing text of `login_missing` for `provider`.
const fn login_missing_text(provider: Provider) -> &'static str {
    match provider {
        Provider::Claude => {
            "Claude Code on this machine is not signed in; sign in with claude, then retry"
        }
        Provider::Codex => "Codex on this machine is not signed in; sign in with codex, then retry",
    }
}

impl Credential {
    /// Resolves the credential of a Run of `provider` signed in by
    /// `login`. The store path comes from the hub's environment `hub`
    /// (`CLAUDE_CONFIG_DIR` or `CODEX_HOME`, an empty value counting as
    /// unset) or else from the operator's home folder `home`. The file is
    /// never opened: only its existence is checked.
    ///
    /// # Errors
    ///
    /// Returns [`CredentialError::LoginMissing`] under
    /// [`Login::Subscription`] when the store is not a file.
    pub fn resolve(
        provider: Provider,
        login: Login,
        hub: &HubEnv,
        home: &Path,
    ) -> Result<Self, CredentialError> {
        if login == Login::ApiKey {
            return Ok(Self::ApiKey(provider));
        }
        let (variable, fallback, name) = match provider {
            Provider::Claude => ("CLAUDE_CONFIG_DIR", ".claude", ".credentials.json"),
            Provider::Codex => ("CODEX_HOME", ".codex", "auth.json"),
        };
        let folder = hub
            .get(OsStr::new(variable))
            .filter(|value| !value.is_empty())
            .map_or_else(|| home.join(fallback), PathBuf::from);
        let file = folder.join(name);
        // `is_file` reads the metadata only; the file is never opened.
        if !file.is_file() {
            return Err(CredentialError::LoginMissing {
                provider,
                store: file,
            });
        }
        Ok(match provider {
            Provider::Claude => Self::Claude { folder, file },
            Provider::Codex => Self::Codex { file },
        })
    }

    /// Returns the provider the credential signs in to; `None` for
    /// [`Credential::None`].
    #[must_use]
    pub const fn provider(&self) -> Option<Provider> {
        match self {
            Self::None => None,
            Self::ApiKey(provider) => Some(*provider),
            Self::Claude { .. } => Some(Provider::Claude),
            Self::Codex { .. } => Some(Provider::Codex),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{Credential, CredentialError, Login, Provider};
    use crate::env::HubEnv;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// A folder of its own under the system temporary folder, removed when
    /// dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> std::io::Result<Self> {
            let dir = std::env::temp_dir().join(format!(
                "eawf-jail-credential-{name}-{}",
                std::process::id()
            ));
            fs::create_dir_all(&dir)?;
            Ok(Self(dir))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn store(home: &Path, rel: &str) -> std::io::Result<PathBuf> {
        let file = home.join(rel);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&file, "{}")?;
        Ok(file)
    }

    fn hub(pairs: &[(&str, &Path)]) -> HubEnv {
        pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), value.as_os_str().to_owned()))
            .collect()
    }

    #[test]
    fn credential_store_by_provider_claude_binds_only_its_credentials_file() -> TestResult {
        let scratch = Scratch::new("claude")?;
        let home = &scratch.0;
        let file = store(home, ".claude/.credentials.json")?;
        store(home, ".codex/auth.json")?;
        let credential =
            Credential::resolve(Provider::Claude, Login::Subscription, &HubEnv::new(), home)?;
        assert_eq!(
            credential,
            Credential::Claude {
                folder: home.join(".claude"),
                file,
            }
        );
        Ok(())
    }

    #[test]
    fn credential_store_by_provider_claude_folder_follows_claude_config_dir() -> TestResult {
        let scratch = Scratch::new("claude-dir")?;
        let folder = scratch.0.join("elsewhere");
        let file = store(&folder, ".credentials.json")?;
        let home = scratch.0.join("home");
        let env = hub(&[("CLAUDE_CONFIG_DIR", &folder)]);
        let credential = Credential::resolve(Provider::Claude, Login::Subscription, &env, &home)?;
        assert_eq!(credential, Credential::Claude { folder, file });
        Ok(())
    }

    #[test]
    fn credential_store_by_provider_empty_config_dir_counts_as_unset() -> TestResult {
        let scratch = Scratch::new("empty-dir")?;
        let home = &scratch.0;
        let file = store(home, ".codex/auth.json")?;
        let env: HubEnv = [(OsString::from("CODEX_HOME"), OsString::new())]
            .into_iter()
            .collect();
        let credential = Credential::resolve(Provider::Codex, Login::Subscription, &env, home)?;
        assert_eq!(credential, Credential::Codex { file });
        Ok(())
    }

    #[test]
    fn credential_store_by_provider_codex_binds_only_its_auth_file() -> TestResult {
        let scratch = Scratch::new("codex")?;
        let codex_home = scratch.0.join("codex-home");
        let file = store(&codex_home, "auth.json")?;
        store(&scratch.0, ".claude/.credentials.json")?;
        let env = hub(&[("CODEX_HOME", &codex_home)]);
        let credential =
            Credential::resolve(Provider::Codex, Login::Subscription, &env, &scratch.0)?;
        assert_eq!(credential, Credential::Codex { file });
        Ok(())
    }

    #[test]
    fn credential_store_by_provider_missing_store_refuses_with_login_missing() -> TestResult {
        let scratch = Scratch::new("missing")?;
        let home = &scratch.0;
        // The other provider's store exists; it must not stand in.
        store(home, ".codex/auth.json")?;
        let refused =
            Credential::resolve(Provider::Claude, Login::Subscription, &HubEnv::new(), home);
        assert_eq!(
            refused,
            Err(CredentialError::LoginMissing {
                provider: Provider::Claude,
                store: home.join(".claude/.credentials.json"),
            })
        );
        store(home, ".claude/.credentials.json")?;
        fs::remove_file(home.join(".codex/auth.json"))?;
        let refused =
            Credential::resolve(Provider::Codex, Login::Subscription, &HubEnv::new(), home);
        assert!(
            matches!(
                refused,
                Err(CredentialError::LoginMissing {
                    provider: Provider::Codex,
                    ..
                })
            ),
            "{refused:?}"
        );
        Ok(())
    }

    #[test]
    fn credential_store_by_provider_a_folder_in_place_of_the_file_is_missing() -> TestResult {
        let scratch = Scratch::new("folder")?;
        fs::create_dir_all(scratch.0.join(".claude/.credentials.json"))?;
        let refused = Credential::resolve(
            Provider::Claude,
            Login::Subscription,
            &HubEnv::new(),
            &scratch.0,
        );
        assert!(
            matches!(refused, Err(CredentialError::LoginMissing { .. })),
            "{refused:?}"
        );
        Ok(())
    }

    #[test]
    fn credential_store_by_provider_api_key_binds_no_file() -> TestResult {
        // No store exists at all; an API key login needs none.
        let home = Path::new("no-such-home");
        for provider in [Provider::Claude, Provider::Codex] {
            let credential = Credential::resolve(provider, Login::ApiKey, &HubEnv::new(), home)?;
            assert_eq!(credential, Credential::ApiKey(provider));
            assert_eq!(credential.provider(), Some(provider));
        }
        Ok(())
    }

    #[test]
    fn credential_store_by_provider_login_missing_names_the_sign_in_command() {
        let refusal = CredentialError::LoginMissing {
            provider: Provider::Claude,
            store: PathBuf::from("store"),
        };
        assert_eq!(
            refusal.to_string(),
            "login_missing: Claude Code on this machine is not signed in; sign in with claude, then retry"
        );
    }
}
