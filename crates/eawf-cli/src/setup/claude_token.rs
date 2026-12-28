//! Saving the operator's one-year Claude token, which `claude setup-token`
//! prints, in the hub home. The operator makes the token and types it in;
//! nothing here signs in, and nothing but the token file holds it.

use std::fmt;
use std::fs;
use std::io;
use std::path::PathBuf;

use eawf_platform::replace::write_private;

use super::{Context, now, record};

/// How every Anthropic API key starts.
const API_KEY_PREFIX: &str = "sk-ant-api";

/// The checklist item `setup.json` records the token file for.
const ITEM: &str = "accounts";

/// Why a token was not saved. No variant holds what was typed.
#[derive(Debug)]
pub enum TokenError {
    /// Nothing was typed.
    Empty,
    /// The text holds white space or a control character.
    Spaced,
    /// The text is an API key, which is billed apart from the plan.
    ApiKey,
    /// The token file or its record cannot be written.
    Write(io::Error),
}

impl fmt::Display for TokenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("nothing was typed"),
            Self::Spaced => f.write_str("the text holds white space or a control character"),
            Self::ApiKey => f.write_str("the text is an API key and no token of a Claude plan"),
            Self::Write(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for TokenError {}

/// Saves `typed` as the Claude token of the instance in `context`, whole
/// in place of an earlier one and readable by this user only, and records
/// the file, not the token, in the hub home's `setup.json`. A missing hub
/// home is created.
///
/// Returns the token file.
///
/// # Errors
///
/// Returns [`TokenError`]: `typed` is empty, holds white space or a
/// control character or is an API key, and nothing was written; or a file
/// cannot be written.
pub fn save(context: &Context, typed: &str) -> Result<PathBuf, TokenError> {
    if typed.is_empty() {
        return Err(TokenError::Empty);
    }
    if typed.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(TokenError::Spaced);
    }
    if typed.starts_with(API_KEY_PREFIX) {
        return Err(TokenError::ApiKey);
    }
    write(context, typed).map_err(TokenError::Write)
}

fn write(context: &Context, token: &str) -> io::Result<PathBuf> {
    let file = context.roots.claude_token.clone();
    let hub_home = &context.roots.hub_home;
    fs::create_dir_all(hub_home)?;
    write_private(&file, token.as_bytes())?;
    let written = std::slice::from_ref(&file);
    record(hub_home, &context.version, ITEM, written, &now()?)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use eawf_layout::{Instance, System, User};
    use tempfile::TempDir;

    use super::super::{Context, SETUP_FILE};
    use super::{TokenError, save};

    fn context(home: &TempDir) -> Context {
        let user = User {
            system: System::host(),
            env: [("EAWF_HOME", home.path().join("hub"))]
                .into_iter()
                .collect(),
            home: home.path().to_path_buf(),
        };
        Context {
            instance: "dev".to_owned(),
            version: "0.1.0".parse().unwrap(),
            roots: user.roots(&Instance::parse("dev").unwrap()),
            user,
            exe: home.path().join("eawf"),
            bin_dir: home.path().to_path_buf(),
            path: None,
        }
    }

    /// A made-up value of the kind `kind`, joined so that no file holds
    /// the look of a credential.
    fn sample(kind: &str) -> String {
        ["sk-", "ant-", kind, "01-", "made-up"].concat()
    }

    #[test]
    fn a_saved_token_is_the_whole_file_and_a_second_one_replaces_it() {
        let home = TempDir::new().unwrap();
        let context = context(&home);
        for token in [format!("{}-and-longer", sample("oat")), sample("oat")] {
            let file = save(&context, &token).unwrap();
            assert_eq!(file, context.roots.claude_token);
            assert_eq!(fs::read_to_string(&file).unwrap(), token);
            let record = fs::read_to_string(context.roots.hub_home.join(SETUP_FILE)).unwrap();
            assert_eq!(record.matches("claude-token").count(), 1, "{record}");
            assert!(!record.contains("made-up"), "{record}");
        }
    }

    #[test]
    fn text_that_is_no_token_is_refused_unnamed_and_leaves_the_file() {
        let home = TempDir::new().unwrap();
        let context = context(&home);
        let refused = |typed: &str| {
            let error = save(&context, typed).unwrap_err();
            for text in [error.to_string(), format!("{error:?}")] {
                assert!(!text.contains("made-up"), "{text}");
            }
            error
        };
        assert!(matches!(refused(""), TokenError::Empty));
        assert!(!context.roots.hub_home.exists());

        save(&context, &sample("oat")).unwrap();
        assert!(matches!(refused(""), TokenError::Empty));
        for typed in [
            "made up",
            " made-up",
            "made-up ",
            "made-up\t",
            "made-up\r",
            "made-up\u{7f}",
            "made-up\u{a0}",
            " ",
        ] {
            assert!(matches!(refused(typed), TokenError::Spaced), "{typed:?}");
        }
        assert!(matches!(refused(&sample("api")), TokenError::ApiKey));
        let kept = fs::read_to_string(&context.roots.claude_token).unwrap();
        assert_eq!(kept, sample("oat"));
    }

    #[test]
    fn a_token_file_that_cannot_be_replaced_is_a_write_error() {
        let home = TempDir::new().unwrap();
        let context = context(&home);
        fs::create_dir_all(&context.roots.claude_token).unwrap();
        let error = save(&context, &sample("oat")).unwrap_err();
        assert!(matches!(error, TokenError::Write(_)), "{error:?}");
        assert!(!context.roots.hub_home.join(SETUP_FILE).exists());
    }
}
