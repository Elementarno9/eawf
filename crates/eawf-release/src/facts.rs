//! The remote facts the preflight reads: releases, check runs, the gate's
//! release manifest with its attestation, and what npm serves.
//!
//! The preflight sees them only through [`Facts`], so its decisions can be
//! tested against a fake source. [`GitHubNpm`] is the real source: it calls
//! `gh` and `npm` in the repository folder.

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde::Deserialize;

use crate::preflight::Scratch;
use crate::version::ReleaseVersion;

/// The file name of the manifest inside the gate's `dist-<sha>` artefact.
const MANIFEST_FILE: &str = "release-manifest.json";

/// One GitHub Release of the repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// The tag name, for example `v0.1.0-dev.1`.
    pub tag: String,
    /// Whether the release is still a draft.
    pub draft: bool,
}

/// One check run on a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckRun {
    /// The check name, for example `gate-suite` or `nightly-linux`.
    pub name: String,
    /// The conclusion as GitHub reports it (`success`, `failure`, ...), or
    /// `None` while the run has not completed.
    pub conclusion: Option<String>,
}

/// The `release-manifest.json` of the gate artefact `dist-<sha>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GateManifest {
    /// The file's text, not yet checked.
    pub text: String,
    /// The outcome of verifying the file's attestation.
    pub attestation: Attestation,
}

/// The outcome of verifying an attestation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Attestation {
    /// The attestation verified for this repository.
    Verified,
    /// The verifier refused the file; the text is its reason.
    Refused(String),
}

/// A source of the remote release facts.
pub trait Facts {
    /// Every GitHub Release of the repository, drafts included.
    ///
    /// # Errors
    ///
    /// A [`FactsError`] when the source cannot be asked.
    fn releases(&self) -> Result<Vec<Release>, FactsError>;

    /// Every check run on commit `sha`, of every workflow.
    ///
    /// # Errors
    ///
    /// A [`FactsError`] when the source cannot be asked.
    fn check_runs(&self, sha: &str) -> Result<Vec<CheckRun>, FactsError>;

    /// The manifest in the gate artefact `dist-<sha>`, or `None` when no such
    /// artefact or no manifest in it exists.
    ///
    /// # Errors
    ///
    /// A [`FactsError`] when the source cannot be asked.
    fn gate_manifest(&self, sha: &str) -> Result<Option<GateManifest>, FactsError>;

    /// The `dist.integrity` npm serves for `package` at `version`, or `None`
    /// when npm does not serve that version.
    ///
    /// # Errors
    ///
    /// A [`FactsError`] when the source cannot be asked.
    fn npm_integrity(
        &self,
        package: &str,
        version: &ReleaseVersion,
    ) -> Result<Option<String>, FactsError>;
}

/// The real source: `gh` for GitHub, `npm` for the registry, both run in the
/// repository folder so `gh` resolves the repository from its remote.
#[derive(Debug, Clone)]
pub struct GitHubNpm {
    dir: PathBuf,
}

impl GitHubNpm {
    /// A source that runs its programs in `dir`, a folder of the repository.
    #[must_use]
    pub fn new(dir: &Path) -> Self {
        Self {
            dir: dir.to_owned(),
        }
    }

    fn run(&self, program: &'static str, args: &[&str]) -> Result<Output, FactsError> {
        Command::new(program)
            .args(args)
            .current_dir(&self.dir)
            .output()
            .map_err(|source| FactsError::Unavailable { program, source })
    }

    /// Runs `program` and returns its standard output, failing on a non-zero
    /// exit.
    fn stdout(&self, program: &'static str, args: &[&str]) -> Result<String, FactsError> {
        let output = self.run(program, args)?;
        if !output.status.success() {
            return Err(failed(program, args, &output));
        }
        String::from_utf8(output.stdout).map_err(|_| FactsError::Malformed {
            command: command_line(program, args),
            detail: "output is not UTF-8".to_owned(),
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReleaseRow {
    #[serde(rename = "tagName")]
    tag_name: String,
    #[serde(rename = "isDraft")]
    is_draft: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckRunRow {
    name: String,
    conclusion: Option<String>,
}

impl Facts for GitHubNpm {
    fn releases(&self) -> Result<Vec<Release>, FactsError> {
        let args = [
            "release",
            "list",
            "--limit",
            "1000",
            "--json",
            "tagName,isDraft",
        ];
        let text = self.stdout("gh", &args)?;
        let rows: Vec<ReleaseRow> = parse_json("gh", &args, &text)?;
        Ok(rows
            .into_iter()
            .map(|row| Release {
                tag: row.tag_name,
                draft: row.is_draft,
            })
            .collect())
    }

    fn check_runs(&self, sha: &str) -> Result<Vec<CheckRun>, FactsError> {
        let endpoint = format!("repos/{{owner}}/{{repo}}/commits/{sha}/check-runs?per_page=100");
        let args = [
            "api",
            "--paginate",
            &endpoint,
            "--jq",
            ".check_runs[] | {name, conclusion}",
        ];
        let text = self.stdout("gh", &args)?;
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let row: CheckRunRow = parse_json("gh", &args, line)?;
                Ok(CheckRun {
                    name: row.name,
                    conclusion: row.conclusion,
                })
            })
            .collect()
    }

    fn gate_manifest(&self, sha: &str) -> Result<Option<GateManifest>, FactsError> {
        let scratch = Scratch::create().map_err(|source| FactsError::Scratch { source })?;
        let artefact = format!("dist-{sha}");
        let folder = scratch.path().to_string_lossy().into_owned();
        let args = ["run", "download", "--name", &artefact, "--dir", &folder];
        let output = self.run("gh", &args)?;
        if !output.status.success() {
            // gh reports a missing artefact with this text and exit 1, the
            // same status as a failed call, so the text tells them apart.
            if String::from_utf8_lossy(&output.stderr).contains("no valid artifacts found") {
                return Ok(None);
            }
            return Err(failed("gh", &args, &output));
        }
        let file = scratch.path().join(MANIFEST_FILE);
        let text = match std::fs::read_to_string(&file) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(source) => return Err(FactsError::Scratch { source }),
        };
        let repository = self.stdout(
            "gh",
            &[
                "repo",
                "view",
                "--json",
                "nameWithOwner",
                "--jq",
                ".nameWithOwner",
            ],
        )?;
        let path = file.to_string_lossy().into_owned();
        let verify = self.run(
            "gh",
            &["attestation", "verify", &path, "--repo", repository.trim()],
        )?;
        let attestation = if verify.status.success() {
            Attestation::Verified
        } else {
            Attestation::Refused(last_line(&verify.stderr))
        };
        Ok(Some(GateManifest { text, attestation }))
    }

    fn npm_integrity(
        &self,
        package: &str,
        version: &ReleaseVersion,
    ) -> Result<Option<String>, FactsError> {
        let spec = format!("{package}@{version}");
        let args = ["view", &spec, "dist.integrity", "--json"];
        let output = self.run("npm", &args)?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        if !output.status.success() {
            // npm exits non-zero with code E404 when the package is unknown.
            if stdout.contains("E404") || String::from_utf8_lossy(&output.stderr).contains("E404") {
                return Ok(None);
            }
            return Err(failed("npm", &args, &output));
        }
        // An unknown version of a known package prints nothing and exits 0.
        if stdout.trim().is_empty() {
            return Ok(None);
        }
        parse_json("npm", &args, &stdout).map(Some)
    }
}

fn parse_json<T: serde::de::DeserializeOwned>(
    program: &str,
    args: &[&str],
    text: &str,
) -> Result<T, FactsError> {
    serde_json::from_str(text).map_err(|error| FactsError::Malformed {
        command: command_line(program, args),
        detail: error.to_string(),
    })
}

fn failed(program: &str, args: &[&str], output: &Output) -> FactsError {
    FactsError::Failed {
        command: command_line(program, args),
        status: output.status.code(),
        stderr: last_line(&output.stderr),
    }
}

fn command_line(program: &str, args: &[&str]) -> String {
    std::iter::once(program)
        .chain(args.iter().copied())
        .collect::<Vec<_>>()
        .join(" ")
}

fn last_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or_default()
        .trim()
        .to_owned()
}

/// A remote fact that could not be learnt: the source itself failed, which
/// says nothing about the release.
#[derive(Debug, thiserror::Error)]
pub enum FactsError {
    /// The program could not be started.
    #[error("facts_unavailable: cannot run {program}: {source}")]
    Unavailable {
        /// The program name.
        program: &'static str,
        /// The start error.
        #[source]
        source: io::Error,
    },
    /// The program exited non-zero.
    #[error("facts_failed: {command} exited with {status:?}: {stderr}")]
    Failed {
        /// The command line.
        command: String,
        /// The exit code, `None` when a signal ended the program.
        status: Option<i32>,
        /// The last line the program wrote to standard error.
        stderr: String,
    },
    /// The program printed output of an unexpected shape.
    #[error("facts_malformed: {command}: {detail}")]
    Malformed {
        /// The command line.
        command: String,
        /// What was wrong with the output.
        detail: String,
    },
    /// A scratch folder for a download could not be used.
    #[error("facts_scratch: {source}")]
    Scratch {
        /// The file system error.
        #[source]
        source: io::Error,
    },
}
