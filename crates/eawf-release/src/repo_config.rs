//! The release leaves of the repository file `.ea/config.toml`.
//!
//! The leaves the release flow reads are modelled: `schema_version`,
//! `vcs.integration_branch`, `vcs.release_branch` and `release.targets`,
//! beside the `[project]` table every managed repository carries. Any other
//! leaf is refused, so a file this reader cannot fully interpret never
//! drives a release.

use std::fmt;
use std::io;
use std::path::Path;

use eawf_model::keys::ProjectCode;
use eawf_store::Repo;
use serde::Deserialize;

/// The path of the repository file, relative to the top of the tree.
pub const PATH: &str = Repo::CONFIG_REL;

/// The integration branch of a repository whose file does not name one.
const DEFAULT_INTEGRATION_BRANCH: &str = "main";

/// One release target of `release.targets`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    /// A GitHub Release with the gate's files.
    Github,
    /// The npm packages.
    Npm,
    /// Only the tag; the repository's own workflow releases.
    Tag,
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Github => "github",
            Self::Npm => "npm",
            Self::Tag => "tag",
        })
    }
}

/// The release leaves of one repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoConfig {
    /// `vcs.integration_branch`: the branch pull requests land on.
    pub integration_branch: String,
    /// `vcs.release_branch`: the branch a stable release moves, when set.
    pub release_branch: Option<String>,
    /// `release.targets`, in file order; empty means the repository does not
    /// release.
    pub targets: Vec<Target>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    schema_version: SchemaVersion,
    #[expect(
        dead_code,
        reason = "parsed to hold the table to its closed keys; the release flow reads none"
    )]
    #[serde(default)]
    project: Option<Project>,
    #[serde(default)]
    vcs: Vcs,
    #[serde(default)]
    release: Release,
}

/// The store format marker; eawf 0.1.0 writes and reads format 2 only.
#[derive(Debug, Deserialize)]
enum SchemaVersion {
    #[serde(rename = "2.0")]
    V2,
}

/// `[project]`: the keys spec 22 allows there. The code is parsed as a
/// [`ProjectCode`], so a file with a malformed code never drives a release.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Project {
    #[expect(dead_code, reason = "parsed to hold the table to its closed keys")]
    code: ProjectCode,
    #[expect(dead_code, reason = "parsed to hold the table to its closed keys")]
    #[serde(default)]
    name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Vcs {
    integration_branch: Option<String>,
    release_branch: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Release {
    #[serde(default)]
    targets: Vec<Target>,
}

impl RepoConfig {
    /// Reads the release leaves from `.ea/config.toml` under `root`, the top
    /// folder of a checkout or of an extracted tree.
    ///
    /// A tree without the file gets the defaults: integration branch `main`,
    /// no release branch, no targets.
    ///
    /// # Errors
    ///
    /// - [`RepoConfigError::Unreadable`] when the file exists but cannot be
    ///   read as UTF-8 text.
    /// - Every error of [`RepoConfig::from_toml`].
    pub fn read(root: &Path) -> Result<Self, RepoConfigError> {
        match std::fs::read_to_string(root.join(PATH)) {
            Ok(text) => Self::from_toml(&text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Self {
                integration_branch: DEFAULT_INTEGRATION_BRANCH.to_owned(),
                release_branch: None,
                targets: Vec::new(),
            }),
            Err(source) => Err(RepoConfigError::Unreadable { source }),
        }
    }

    /// Parses the text of `.ea/config.toml`.
    ///
    /// # Errors
    ///
    /// - [`RepoConfigError::Invalid`] when the text is not TOML of the
    ///   modelled shape: a missing or unknown `schema_version`, an unknown
    ///   leaf, a wrong type, a malformed `project.code` or an unknown
    ///   target.
    /// - [`RepoConfigError::TargetsInvalid`] when `tag` is combined with
    ///   another target.
    pub fn from_toml(text: &str) -> Result<Self, RepoConfigError> {
        let file: File = toml::from_str(text)?;
        let SchemaVersion::V2 = file.schema_version;
        let targets = file.release.targets;
        if targets.contains(&Target::Tag) && targets.len() > 1 {
            return Err(RepoConfigError::TargetsInvalid { targets });
        }
        Ok(Self {
            integration_branch: file
                .vcs
                .integration_branch
                .unwrap_or_else(|| DEFAULT_INTEGRATION_BRANCH.to_owned()),
            release_branch: file.vcs.release_branch,
            targets,
        })
    }
}

/// A repository file that cannot drive the release flow.
#[derive(Debug, thiserror::Error)]
pub enum RepoConfigError {
    /// The file exists but cannot be read.
    #[error("config_unreadable: {PATH}: {source}")]
    Unreadable {
        /// The read error.
        #[source]
        source: io::Error,
    },
    /// The text is not TOML of the modelled shape.
    #[error("config_invalid: {PATH}: {0}")]
    Invalid(#[from] toml::de::Error),
    /// `tag` is combined with another target.
    #[error("release_targets_invalid: {}", list(targets))]
    TargetsInvalid {
        /// The targets as the file lists them.
        targets: Vec<Target>,
    },
}

fn list(targets: &[Target]) -> String {
    let names: Vec<String> = targets.iter().map(Target::to_string).collect();
    format!("[{}]", names.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_config_reads_the_release_leaves() {
        let config = RepoConfig::from_toml(
            "schema_version = \"2.0\"\n[vcs]\nintegration_branch = \"dev\"\nrelease_branch = \"main\"\n[release]\ntargets = [\"github\", \"npm\"]\n",
        )
        .unwrap();
        assert_eq!(
            config,
            RepoConfig {
                integration_branch: "dev".to_owned(),
                release_branch: Some("main".to_owned()),
                targets: vec![Target::Github, Target::Npm],
            }
        );
    }

    #[test]
    fn repo_config_reads_past_the_project_table() {
        let config = RepoConfig::from_toml(
            "schema_version = \"2.0\"\n\n[project]\ncode = \"EAWF\"\nname = \"Example service\"\n\n[vcs]\nintegration_branch = \"dev\"\n",
        )
        .unwrap();
        assert_eq!(config.integration_branch, "dev");
        assert!(config.targets.is_empty());
    }

    #[test]
    fn repo_config_refuses_a_malformed_project_code() {
        for code in ["abc", "A", "1AB", "AB C", "ABCDEFGHIJKLMNOPQ", ""] {
            let text = format!("schema_version = \"2.0\"\n[project]\ncode = \"{code}\"\n");
            assert!(
                matches!(
                    RepoConfig::from_toml(&text),
                    Err(RepoConfigError::Invalid(_))
                ),
                "{code:?} was accepted"
            );
        }
    }

    #[test]
    fn repo_config_accepts_project_codes_at_both_length_bounds() {
        for code in ["AB", "A_-9ABCDEFGHIJKL"] {
            let text = format!("schema_version = \"2.0\"\n[project]\ncode = \"{code}\"\n");
            assert!(RepoConfig::from_toml(&text).is_ok(), "{code:?} was refused");
        }
    }

    #[test]
    fn repo_config_defaults_each_absent_leaf() {
        let config = RepoConfig::from_toml("schema_version = \"2.0\"\n").unwrap();
        assert_eq!(config.integration_branch, "main");
        assert_eq!(config.release_branch, None);
        assert!(config.targets.is_empty());
    }

    #[test]
    fn repo_config_defaults_a_tree_without_the_file() {
        let tree = tempfile::tempdir().unwrap();
        let config = RepoConfig::read(tree.path()).unwrap();
        assert_eq!(config.integration_branch, "main");
        assert!(config.targets.is_empty());
    }

    #[test]
    fn repo_config_refuses_unknown_leaves_and_schema_versions() {
        for text in [
            "",
            "schema_version = \"1.0\"\n",
            "schema_version = 2\n",
            "schema_version = \"2.0\"\n[vcs]\nhost = \"github\"\n",
            "schema_version = \"2.0\"\n[project]\ncode = \"ABC\"\nowner = \"x\"\n",
            "schema_version = \"2.0\"\n[project]\nname = \"Example\"\n",
            "schema_version = \"2.0\"\n[release]\ntargets = [\"pypi\"]\n",
            "schema_version = \"2.0\"\n[release]\ntargets = \"github\"\n",
        ] {
            assert!(
                matches!(
                    RepoConfig::from_toml(text),
                    Err(RepoConfigError::Invalid(_))
                ),
                "{text:?} was accepted"
            );
        }
    }

    #[test]
    fn repo_config_refuses_tag_with_another_target() {
        let error = RepoConfig::from_toml(
            "schema_version = \"2.0\"\n[release]\ntargets = [\"tag\", \"github\"]\n",
        )
        .unwrap_err();
        assert!(matches!(error, RepoConfigError::TargetsInvalid { .. }));
        assert_eq!(error.to_string(), "release_targets_invalid: [tag, github]");
    }

    #[test]
    fn repo_config_accepts_tag_alone() {
        let config =
            RepoConfig::from_toml("schema_version = \"2.0\"\n[release]\ntargets = [\"tag\"]\n")
                .unwrap();
        assert_eq!(config.targets, [Target::Tag]);
    }
}
