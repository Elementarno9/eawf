//! `cargo xtask release-facts`: the nothing-to-release cases, the committed
//! configuration it reads, and its exit statuses.

mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

#[cfg(unix)]
use anyhow::bail;
use anyhow::{Context, Result};
use common::TempRepo;
use eawf_release::ReleaseVersion;
use eawf_release::facts::{CheckRun, Facts, FactsError, GateManifest, Release};
use eawf_release::repo_config::{RepoConfig, Target};
use serde_json::Value;
use xtask::release_facts;

const VERSION: &str = "0.1.0-dev.1";

const RELEASING: &str = "schema_version = \"2.0\"\n\n[vcs]\nintegration_branch = \"dev\"\nrelease_branch = \"main\"\n\n[release]\ntargets = [\"github\", \"npm\"]\n";

fn write(repo: &TempRepo, path: &str, contents: &str) -> Result<()> {
    let path = repo.path().join(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, contents).with_context(|| format!("write {}", path.display()))
}

/// A repository with a workspace version and `config` as `.ea/config.toml`
/// (no file when `None`), committed on `main`.
fn fixture(config: Option<&str>) -> Result<TempRepo> {
    let repo = TempRepo::init()?;
    write(
        &repo,
        "Cargo.toml",
        &format!("[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"{VERSION}\"\n"),
    )?;
    if let Some(config) = config {
        write(&repo, ".ea/config.toml", config)?;
    }
    repo.git(&["add", "--all"])?;
    repo.git(&["commit", "--quiet", "-m", "feat: first"])?;
    Ok(repo)
}

fn targets(list: &str) -> String {
    format!("schema_version = \"2.0\"\n\n[release]\ntargets = {list}\n")
}

fn release_facts(repo: &TempRepo, args: &[&str]) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("release-facts")
        .args(args)
        .current_dir(repo.path())
        .env(
            "GIT_CONFIG_GLOBAL",
            repo.path().join(".git/no-global-config"),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .context("start the xtask binary")
}

fn json(output: &Output) -> Result<Value> {
    serde_json::from_slice(&output.stdout).with_context(|| {
        format!(
            "stdout is not JSON: {}",
            String::from_utf8_lossy(&output.stdout)
        )
    })
}

/// Asserts a `--json` run that exited 0 with nothing to release because of
/// `why`.
fn assert_nothing_to_release(output: &Output, why: &str) -> Result<()> {
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let report = json(output)?;
    assert_eq!(report["release"], false);
    assert_eq!(report["version"], VERSION);
    assert_eq!(report["channel"], "prerelease");
    assert_eq!(report["reason"], format!("nothing to release: {why}"));
    assert_eq!(report["checks"], Value::Array(Vec::new()));
    Ok(())
}

/// A facts source that answers only the releases question; the cases using
/// it never reach the preflight's other questions.
struct Releases(Vec<Release>);

impl Facts for Releases {
    fn releases(&self) -> Result<Vec<Release>, FactsError> {
        Ok(self.0.clone())
    }

    fn check_runs(&self, _sha: &str) -> Result<Vec<CheckRun>, FactsError> {
        Ok(Vec::new())
    }

    fn gate_manifest(&self, _sha: &str) -> Result<Option<GateManifest>, FactsError> {
        Ok(None)
    }

    fn npm_integrity(
        &self,
        _package: &str,
        _version: &ReleaseVersion,
    ) -> Result<Option<String>, FactsError> {
        Ok(None)
    }
}

#[test]
fn release_facts_cli_reads_the_committed_config() -> Result<()> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let config = RepoConfig::read(&root)?;
    assert_eq!(config.integration_branch, "dev");
    assert_eq!(config.release_branch.as_deref(), Some("main"));
    assert_eq!(config.targets, [Target::Github, Target::Npm]);
    Ok(())
}

#[test]
fn release_facts_cli_reports_nothing_to_release_for_empty_targets() -> Result<()> {
    let repo = fixture(Some(&targets("[]")))?;
    let output = release_facts(&repo, &["--sha", "HEAD", "--json"])?;
    assert_nothing_to_release(&output, "release.targets is empty")
}

#[test]
fn release_facts_cli_reports_nothing_to_release_without_a_config_file() -> Result<()> {
    let repo = fixture(None)?;
    let output = release_facts(&repo, &["--sha", "HEAD", "--json"])?;
    assert_nothing_to_release(&output, "release.targets is empty")
}

#[test]
fn release_facts_cli_reports_nothing_to_release_for_target_tag() -> Result<()> {
    let repo = fixture(Some(&targets("[\"tag\"]")))?;
    let output = release_facts(&repo, &["--sha", "HEAD", "--json"])?;
    assert_nothing_to_release(
        &output,
        "release.targets is [tag], which the repository's own workflow releases",
    )
}

#[test]
fn release_facts_cli_reports_nothing_to_release_when_the_tag_exists() -> Result<()> {
    let repo = fixture(Some(RELEASING))?;
    repo.git(&["tag", &format!("v{VERSION}")])?;
    let output = release_facts(&repo, &["--sha", "HEAD", "--json"])?;
    assert_nothing_to_release(&output, &format!("tag v{VERSION} exists"))
}

#[test]
fn release_facts_cli_reports_nothing_to_release_when_the_release_exists() -> Result<()> {
    let repo = fixture(Some(RELEASING))?;
    for draft in [false, true] {
        let facts = Releases(vec![Release {
            tag: format!("v{VERSION}"),
            draft,
        }]);
        let report = release_facts::report(repo.path(), "HEAD", &facts)?;
        assert!(!report.release);
        assert_eq!(
            report.reason.as_deref(),
            Some(format!("nothing to release: release v{VERSION} exists").as_str())
        );
        assert!(report.checks.is_empty());
        assert_eq!(report.exit_code, 0);
    }
    Ok(())
}

#[test]
fn release_facts_cli_reads_the_config_at_the_commit_not_the_working_tree() -> Result<()> {
    let repo = fixture(Some(&targets("[]")))?;
    write(&repo, ".ea/config.toml", RELEASING)?;
    let output = release_facts(&repo, &["--sha", "HEAD", "--json"])?;
    assert_nothing_to_release(&output, "release.targets is empty")
}

#[test]
fn release_facts_cli_prints_the_reason_line_without_json() -> Result<()> {
    let repo = fixture(Some(&targets("[]")))?;
    let output = release_facts(&repo, &["--sha", "HEAD"])?;
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "nothing to release: release.targets is empty\n"
    );
    Ok(())
}

#[test]
fn release_facts_cli_names_each_failed_check_and_exits_1() -> Result<()> {
    // No origin/dev, no changelog, no documents and no gate facts: the
    // preflight runs and fails, naming every failed check.
    let repo = fixture(Some(RELEASING))?;
    let report = release_facts::report(repo.path(), "HEAD", &Releases(Vec::new()))?;
    assert!(!report.release);
    assert_eq!(report.exit_code, 1);
    assert_eq!(
        report.reason.as_deref(),
        Some("preflight failed: P2, P4, P5, P6, P10")
    );
    let failed: Vec<&str> = report
        .checks
        .iter()
        .filter(|check| check.outcome == "failed")
        .map(|check| check.line.as_str())
        .collect();
    assert_eq!(failed.len(), 5);
    for line in failed {
        assert!(line.contains(" failed: "), "{line}");
    }
    Ok(())
}

#[test]
fn release_facts_cli_exits_2_without_a_sha() -> Result<()> {
    let repo = fixture(Some(&targets("[]")))?;
    let output = release_facts(&repo, &["--json"])?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn release_facts_cli_exits_2_for_a_revision_that_is_no_commit() -> Result<()> {
    let repo = fixture(Some(&targets("[]")))?;
    for rev in [
        "0123456789abcdef0123456789abcdef01234567",
        "no-such-branch",
        "HEAD^{tree}",
    ] {
        let output = release_facts(&repo, &["--sha", rev, "--json"])?;
        assert_eq!(output.status.code(), Some(2), "{rev}: {output:?}");
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8(output.stderr)?.contains("is not a commit"));
    }
    Ok(())
}

#[test]
fn release_facts_cli_exits_2_for_an_invalid_config() -> Result<()> {
    let repo = fixture(Some("schema_version = \"2.0\"\n[vcs]\nhost = \"github\"\n"))?;
    let output = release_facts(&repo, &["--sha", "HEAD", "--json"])?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert!(String::from_utf8(output.stderr)?.contains("config_invalid"));
    Ok(())
}

#[test]
fn release_facts_cli_exits_3_when_git_cannot_run() -> Result<()> {
    let repo = fixture(Some(&targets("[]")))?;
    let empty = tempfile::tempdir()?;
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["release-facts", "--sha", "HEAD", "--json"])
        .current_dir(repo.path())
        .env("PATH", empty.path())
        .output()?;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(String::from_utf8(output.stderr)?.contains("git_unavailable"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn release_facts_cli_exits_3_when_gh_cannot_run() -> Result<()> {
    let repo = fixture(Some(RELEASING))?;
    let Some(git) = std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join("git"))
        .find(|path| path.is_file())
    else {
        bail!("no git on PATH");
    };
    let only_git = tempfile::tempdir()?;
    std::os::unix::fs::symlink(git, only_git.path().join("git"))?;
    let output = Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(["release-facts", "--sha", "HEAD", "--json"])
        .current_dir(repo.path())
        .env("PATH", only_git.path())
        .env(
            "GIT_CONFIG_GLOBAL",
            repo.path().join(".git/no-global-config"),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()?;
    assert_eq!(output.status.code(), Some(3), "{output:?}");
    assert!(String::from_utf8(output.stderr)?.contains("cannot run gh"));
    Ok(())
}
