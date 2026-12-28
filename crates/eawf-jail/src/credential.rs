//! What a Run's provider client signs in with.
//!
//! A Claude Run on a plan login gets the one-year token `eawf setup
//! --claude-token` saved, in its environment, so nothing of the operator's
//! Claude folder is exposed to it. A Codex Run gets the operator's login
//! file read-only: the hub checks only that the file exists, and never
//! opens, copies or parses it.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::{fmt, fs, io};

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
    /// The operator's plan with the provider: the saved one-year token for
    /// Claude, the login file of the provider's own program for Codex.
    Subscription,
    /// An API key in the hub's environment, passed by name through the
    /// environment allow-list; no file is bound.
    ApiKey,
}

/// The one-year Claude token `claude setup-token` made.
///
/// Its text leaves the type through the environment of a Claude Run only:
/// `Debug` hides it, and the type has no `Display` and no `Serialize`.
#[derive(Clone, PartialEq, Eq)]
pub struct ClaudeToken(String);

impl fmt::Debug for ClaudeToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ClaudeToken(hidden)")
    }
}

impl ClaudeToken {
    /// Reads the token saved in `file`.
    ///
    /// # Errors
    ///
    /// Returns the [`TokenFault`] when `file` holds no usable token.
    pub fn read(file: &Path) -> Result<Self, TokenFault> {
        let text = fs::read_to_string(file).map_err(|error| {
            if error.kind() == io::ErrorKind::NotFound {
                TokenFault::Missing
            } else {
                TokenFault::Unreadable(error.kind())
            }
        })?;
        if text.is_empty() {
            return Err(TokenFault::Empty);
        }
        if text.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(TokenFault::Spaced);
        }
        Ok(Self(text))
    }

    /// Returns the token itself, for the environment of a Claude Run.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

/// Why a file holds no usable Claude token. No fault holds any of the
/// file's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TokenFault {
    /// The file does not exist.
    #[error("eawf holds no Claude token")]
    Missing,
    /// The file exists and cannot be read as text.
    #[error("the saved Claude token cannot be read ({0})")]
    Unreadable(io::ErrorKind),
    /// The file is empty.
    #[error("the saved Claude token is empty")]
    Empty,
    /// The text holds white space or a control character, which no token
    /// has.
    #[error("the saved Claude token holds white space or a control character")]
    Spaced,
}

/// The credential a jail exposes: at most the one of the Run's own
/// provider, so a Claude Run never sees the Codex file and the reverse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Credential {
    /// No provider at all, for a jail that runs repository code and no
    /// agent, such as a gate's: it binds no store, passes no provider
    /// variable and names no provider home.
    None,
    /// An API key login of the provider; the jail binds no file.
    ApiKey(Provider),
    /// Claude under `subscription`: the jail's environment holds the token
    /// and the jail binds no file.
    Claude {
        /// The saved one-year token.
        token: ClaudeToken,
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
    /// Under `subscription` no usable Claude token is saved.
    #[error(
        "login_missing: {0}; make one with `claude setup-token`, then save it with `eawf setup --claude-token`"
    )]
    ClaudeToken(TokenFault),
    /// Under `subscription` the Codex login file does not exist, so Codex
    /// is not signed in on this machine.
    #[error(
        "login_missing: Codex on this machine is not signed in; sign in with codex, then retry"
    )]
    CodexLogin {
        /// The path that does not exist.
        store: PathBuf,
    },
}

impl Credential {
    /// Resolves the credential of a Run of `provider` signed in by
    /// `login`. Under [`Login::Subscription`] Claude's token is read from
    /// the file `claude_token`. The path of the Codex login comes from
    /// `CODEX_HOME` of the hub's environment `hub` (an empty value counting
    /// as unset) or else from the operator's home folder `home`; only its
    /// existence is checked.
    ///
    /// # Errors
    ///
    /// Returns a [`CredentialError`] under [`Login::Subscription`] when the
    /// provider's login is missing or unusable.
    pub fn resolve(
        provider: Provider,
        login: Login,
        hub: &HubEnv,
        home: &Path,
        claude_token: &Path,
    ) -> Result<Self, CredentialError> {
        if login == Login::ApiKey {
            return Ok(Self::ApiKey(provider));
        }
        match provider {
            Provider::Claude => ClaudeToken::read(claude_token)
                .map(|token| Self::Claude { token })
                .map_err(CredentialError::ClaudeToken),
            Provider::Codex => {
                let file = hub
                    .get(OsStr::new("CODEX_HOME"))
                    .filter(|value| !value.is_empty())
                    .map_or_else(|| home.join(".codex"), PathBuf::from)
                    .join("auth.json");
                // `is_file` reads the metadata only.
                if file.is_file() {
                    Ok(Self::Codex { file })
                } else {
                    Err(CredentialError::CodexLogin { store: file })
                }
            }
        }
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

/// The plan credential of a Claude Run in this crate's tests.
#[cfg(test)]
pub(crate) fn claude_plan() -> Credential {
    Credential::Claude {
        token: ClaudeToken("made-up-token".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{ClaudeToken, Credential, CredentialError, Login, Provider, TokenFault};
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

    /// A made-up token, joined at run time.
    fn made_up() -> String {
        ["sk-", "ant-", "oat", "01-", "made-up"].concat()
    }

    fn token_error(file: &Path) -> Option<CredentialError> {
        Credential::resolve(
            Provider::Claude,
            Login::Subscription,
            &HubEnv::new(),
            Path::new("no-such-home"),
            file,
        )
        .err()
    }

    #[test]
    fn claude_on_a_plan_takes_the_saved_token_and_no_login_file() -> TestResult {
        let scratch = Scratch::new("claude")?;
        let home = &scratch.0;
        store(home, ".claude/.credentials.json")?;
        let file = home.join("claude-token");
        // The operator's own login does not stand in for the token.
        assert_eq!(
            token_error(&file),
            Some(CredentialError::ClaudeToken(TokenFault::Missing))
        );

        fs::write(&file, made_up())?;
        let credential = Credential::resolve(
            Provider::Claude,
            Login::Subscription,
            &HubEnv::new(),
            home,
            &file,
        )?;
        assert_eq!(credential.provider(), Some(Provider::Claude));
        let Credential::Claude { token } = &credential else {
            return Err(format!("no token: {credential:?}").into());
        };
        assert_eq!(token.expose(), made_up());
        let shown = format!("{credential:?}");
        assert!(!shown.contains("made-up"), "{shown}");
        Ok(())
    }

    #[test]
    fn a_file_without_a_usable_token_is_named_with_both_commands_and_no_content() -> TestResult {
        let scratch = Scratch::new("unusable")?;
        let file = scratch.0.join("claude-token");
        let token = made_up();
        for (text, fault) in [
            (String::new(), TokenFault::Empty),
            (format!("{token}\n"), TokenFault::Spaced),
            (format!(" {token}"), TokenFault::Spaced),
            (format!("{token} {token}"), TokenFault::Spaced),
            (format!("{token}\u{7f}"), TokenFault::Spaced),
            ("\n".to_owned(), TokenFault::Spaced),
        ] {
            fs::write(&file, text)?;
            assert_eq!(ClaudeToken::read(&file), Err(fault));
            let error = token_error(&file).ok_or("the file is taken for a token")?;
            let shown = error.to_string();
            assert!(shown.starts_with("login_missing: "), "{shown}");
            for command in ["claude setup-token", "eawf setup --claude-token"] {
                assert!(shown.contains(command), "{shown}");
            }
            for shown in [shown, format!("{error:?}")] {
                assert!(!shown.contains("made-up"), "{shown}");
            }
        }
        fs::write(&file, [0xff, 0xfe])?;
        assert!(matches!(
            ClaudeToken::read(&file),
            Err(TokenFault::Unreadable(_))
        ));
        fs::remove_file(&file)?;
        fs::create_dir(&file)?;
        assert!(matches!(
            ClaudeToken::read(&file),
            Err(TokenFault::Unreadable(_))
        ));
        Ok(())
    }

    #[test]
    fn credential_store_by_provider_empty_codex_home_counts_as_unset() -> TestResult {
        let scratch = Scratch::new("empty-dir")?;
        let home = &scratch.0;
        let file = store(home, ".codex/auth.json")?;
        let env: HubEnv = [(OsString::from("CODEX_HOME"), OsString::new())]
            .into_iter()
            .collect();
        let credential = codex(&env, home)?;
        assert_eq!(credential, Credential::Codex { file });
        Ok(())
    }

    /// The credential of a Codex Run on a plan; no Claude token is saved.
    fn codex(env: &HubEnv, home: &Path) -> Result<Credential, CredentialError> {
        let none = home.join("no-token");
        Credential::resolve(Provider::Codex, Login::Subscription, env, home, &none)
    }

    #[test]
    fn credential_store_by_provider_codex_binds_only_its_auth_file() -> TestResult {
        let scratch = Scratch::new("codex")?;
        let codex_home = scratch.0.join("codex-home");
        let file = store(&codex_home, "auth.json")?;
        let env = hub(&[("CODEX_HOME", &codex_home)]);
        assert_eq!(codex(&env, &scratch.0)?, Credential::Codex { file });
        Ok(())
    }

    #[test]
    fn credential_store_by_provider_missing_codex_login_names_codex() -> TestResult {
        let scratch = Scratch::new("missing")?;
        let home = &scratch.0;
        // A saved Claude token must not stand in, nor a folder.
        fs::write(home.join("no-token"), made_up())?;
        fs::create_dir_all(home.join(".codex/auth.json"))?;
        let refused = codex(&HubEnv::new(), home);
        assert_eq!(
            refused,
            Err(CredentialError::CodexLogin {
                store: home.join(".codex/auth.json"),
            })
        );
        assert_eq!(
            refused.err().map(|error| error.to_string()).as_deref(),
            Some(
                "login_missing: Codex on this machine is not signed in; sign in with codex, then retry"
            )
        );
        Ok(())
    }

    #[test]
    fn credential_store_by_provider_api_key_needs_no_file() -> TestResult {
        // Neither login exists; an API key login needs none.
        let home = Path::new("no-such-home");
        for provider in [Provider::Claude, Provider::Codex] {
            let none = home.join("claude-token");
            let credential =
                Credential::resolve(provider, Login::ApiKey, &HubEnv::new(), home, &none)?;
            assert_eq!(credential, Credential::ApiKey(provider));
            assert_eq!(credential.provider(), Some(provider));
        }
        Ok(())
    }
}
