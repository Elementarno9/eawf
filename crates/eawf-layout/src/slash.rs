//! The `/`-separated spelling of a repository-relative path.

use std::fmt;
use std::path::{Path, PathBuf};

/// Returns `rel` with `/` separators, as git, the receipts and the answers
/// spell repository paths on every system.
///
/// `rel` is relative to a checkout's root; a backslash counts as a
/// separator on every system, so a Windows spelling reads the same on
/// Linux. Empty and `.` segments are dropped, so `./a//b\` reads `a/b`.
///
/// # Errors
///
/// Returns [`NotRelative`] when `rel` starts with a separator or with a
/// drive letter and a colon, such as `/a`, `\a`, `\\host\share` or `C:\a`.
pub fn slash(rel: &Path) -> Result<String, NotRelative> {
    let text = rel.to_string_lossy().replace('\\', "/");
    let drive = matches!(text.as_bytes(), [letter, b':', ..] if letter.is_ascii_alphabetic());
    if text.starts_with('/') || drive {
        return Err(NotRelative {
            path: rel.to_path_buf(),
        });
    }
    Ok(text
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/"))
}

/// A path given to [`slash`] that is not relative.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotRelative {
    /// The refused path, as given.
    pub path: PathBuf,
}

impl fmt::Display for NotRelative {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} is not a repository-relative path",
            self.path.display()
        )
    }
}

impl std::error::Error for NotRelative {}

#[cfg(test)]
mod tests {
    use super::*;

    fn slashed(rel: &str) -> Result<String, NotRelative> {
        slash(Path::new(rel))
    }

    #[test]
    fn slash_keeps_a_forward_slash_path() {
        assert_eq!(
            slashed(".ea/state/MLS-0001.json").unwrap(),
            ".ea/state/MLS-0001.json"
        );
    }

    #[test]
    fn slash_keeps_a_single_segment() {
        assert_eq!(slashed(".gitignore").unwrap(), ".gitignore");
    }

    #[test]
    fn slash_turns_an_empty_path_into_an_empty_string() {
        assert_eq!(slashed("").unwrap(), "");
    }

    #[test]
    fn slash_turns_backslashes_into_slashes() {
        assert_eq!(
            slashed(r".ea\state\decisions.jsonl").unwrap(),
            ".ea/state/decisions.jsonl"
        );
    }

    #[test]
    fn slash_turns_mixed_separators_into_slashes() {
        assert_eq!(
            slashed(r".ea\local/research\brief.md").unwrap(),
            ".ea/local/research/brief.md"
        );
    }

    #[test]
    fn slash_drops_empty_and_dot_segments() {
        assert_eq!(slashed(r"./a//b\\c\").unwrap(), "a/b/c");
        assert_eq!(slashed(".").unwrap(), "");
    }

    #[test]
    fn slash_refuses_a_rooted_path() {
        for rel in [
            "/a/b",
            r"\a\b",
            "//host/share/a",
            r"\\host\share\a",
            r"\\?\C:\a",
        ] {
            assert_eq!(
                slashed(rel),
                Err(NotRelative {
                    path: PathBuf::from(rel)
                }),
                "{rel}"
            );
        }
    }

    #[test]
    fn slash_refuses_a_drive_path() {
        for rel in [r"C:\a", "c:/a", "C:a", "Z:"] {
            assert_eq!(
                slashed(rel),
                Err(NotRelative {
                    path: PathBuf::from(rel)
                }),
                "{rel}"
            );
        }
    }

    #[test]
    fn slash_keeps_a_colon_after_a_longer_first_segment() {
        assert_eq!(slashed("ab:c/d").unwrap(), "ab:c/d");
    }
}
