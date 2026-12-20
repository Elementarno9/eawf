//! `.ea/store/rewrite_map.jsonl`: the commit pairs `eawf batch
//! rebind-rewritten` applied after a history was rewritten in place. The
//! importer reads every old commit hash of the ledgers through it, as the
//! 0.7.4 history checks do.

use std::collections::BTreeMap;
use std::path::Path;

use serde::Deserialize;

use super::error::LegacyError;
use super::lines::{Source, read_rows};
use super::release::store_path;

/// One applied rewrite pair.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RewritePair {
    /// The commit the rewrite replaced.
    pub old: String,
    /// The commit that replaced it.
    pub new: String,
    pub applied_at: String,
}

/// Each recorded old commit mapped to the commit it finally became; empty
/// when the tree has no rewrite map.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RewriteMap {
    resolved: BTreeMap<String, String>,
}

/// A commit hash read from a 0.7.4 row, after the rewrite map.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommitRef {
    /// The map records the hash: `new` is the commit it finally became.
    Rewritten {
        /// The hash as the row recorded it.
        old: String,
        /// The end of its chain of rewrite pairs.
        new: String,
    },
    /// The map does not record the hash; it is kept as a legacy reference
    /// and never resolved against the new history.
    Legacy(String),
}

impl RewriteMap {
    /// Translates the hash `sha` through the map.
    ///
    /// Returns [`CommitRef::Rewritten`] for a recorded hash and
    /// [`CommitRef::Legacy`] for any other.
    #[must_use]
    pub fn translate(&self, sha: &str) -> CommitRef {
        match self.resolved.get(sha) {
            Some(new) => CommitRef::Rewritten {
                old: sha.to_owned(),
                new: new.clone(),
            },
            None => CommitRef::Legacy(sha.to_owned()),
        }
    }

    /// Resolves the pairs of `source` in file order: a commit rewritten
    /// twice is followed to the end of its chain, and of two pairs with
    /// the same old commit the later wins, as the later rebind applied it.
    ///
    /// # Errors
    ///
    /// [`LegacyError::RewriteCycle`] when a chain leads back to a commit on
    /// it, a commit mapped to itself included.
    fn resolve(source: &Source<RewritePair>) -> Result<Self, LegacyError> {
        let mut direct = BTreeMap::new();
        let mut line_of = BTreeMap::new();
        for (index, pair) in source.rows.iter().enumerate() {
            direct.insert(pair.old.as_str(), pair.new.as_str());
            line_of.insert(pair.old.as_str(), index + 1);
        }
        let mut resolved = BTreeMap::new();
        for &old in direct.keys() {
            let mut chain = vec![old];
            let mut current = direct[old];
            while let Some(&next) = direct.get(current) {
                if resolved.contains_key(current) {
                    break;
                }
                if chain.contains(&current) {
                    return Err(LegacyError::RewriteCycle {
                        file: source.path.clone(),
                        line: line_of[current],
                        commit: current.to_owned(),
                    });
                }
                chain.push(current);
                current = next;
            }
            let end = resolved
                .get(current)
                .cloned()
                .unwrap_or_else(|| current.to_owned());
            for commit in chain {
                resolved.insert(commit.to_owned(), end.clone());
            }
        }
        Ok(Self { resolved })
    }
}

/// Reads the rewrite map of the tree at `root`, the main checkout.
///
/// Returns the pairs as read, `None` when the file is absent, and the
/// resolved map.
///
/// # Errors
///
/// [`LegacyError::Row`] for a line that is not a rewrite pair,
/// [`LegacyError::RewriteCycle`] for pairs forming a cycle and
/// [`LegacyError::Io`] for an unreadable file.
pub(super) fn read_rewrite_map(
    root: &Path,
) -> Result<(Option<Source<RewritePair>>, RewriteMap), LegacyError> {
    let rel = store_path("rewrite_map");
    if !root.join(&rel).is_file() {
        return Ok((None, RewriteMap::default()));
    }
    let source = read_rows(root, rel)?;
    let map = RewriteMap::resolve(&source)?;
    Ok((Some(source), map))
}
