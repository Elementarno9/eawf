//! The git tier of a repository-relative path under `.ea/`.

use std::path::{Component, Path};

/// Where a repository-relative path sits, as far as git and the store's
/// write guard are concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathClass {
    /// One of the four committed files: `.ea/config.toml`, `.ea/rules.yaml`,
    /// `.ea/state/MLS-NNNN.json` and `.ea/state/decisions.jsonl`.
    Committed,
    /// `.ea/local/` or anything under it: ignored by git.
    Local,
    /// `.ea/worktrees/<name>/` or anything under it: a linked worktree.
    Worktree,
    /// Anything else, including `.ea/` itself, its bare `state/` and
    /// `worktrees/` folders, every 0.7 path, and every path outside `.ea/`.
    Unknown,
}

/// Classifies `rel`, a path relative to the main checkout, such as
/// `.ea/state/MLS-0001.json`.
///
/// A `./` component is skipped. A path that is absolute or holds `..` names
/// no fixed place in the tree and is [`PathClass::Unknown`].
#[must_use]
pub fn classify(rel: &Path) -> PathClass {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(part) => match part.to_str() {
                Some(part) => parts.push(part),
                None => return PathClass::Unknown,
            },
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return PathClass::Unknown;
            }
        }
    }
    match parts.as_slice() {
        [".ea", "config.toml" | "rules.yaml"] | [".ea", "state", "decisions.jsonl"] => {
            PathClass::Committed
        }
        [".ea", "state", file] if is_seal_name(file) => PathClass::Committed,
        [".ea", "local", ..] => PathClass::Local,
        [".ea", "worktrees", _, ..] => PathClass::Worktree,
        _ => PathClass::Unknown,
    }
}

/// Matches `MLS-` followed by exactly four ASCII digits and `.json`.
fn is_seal_name(file: &str) -> bool {
    file.strip_prefix("MLS-")
        .and_then(|rest| rest.strip_suffix(".json"))
        .is_some_and(|digits| digits.len() == 4 && digits.bytes().all(|b| b.is_ascii_digit()))
}
