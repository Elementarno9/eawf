use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use eawf_release::facts::{Attestation, CheckRun, Facts, FactsError, GateManifest, Release};
use eawf_release::preflight::{
    self, CheckId, CheckResult, Outcome, Subject, Tree, WorkspaceVersionError,
};
use eawf_release::repo_config::RepoConfig;
use eawf_release::{PLATFORMS, Platform, ReleaseVersion};
use serde_json::json;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The workspace version, which the repository's limitations page names, so
/// copies of the repository's documents pass P10 at it.
const VERSION: &str = env!("CARGO_PKG_VERSION");

const INTEGRITY: &str = "sha512-AAAA";

const CONFIG: &str = "schema_version = \"2.0\"\n\n[vcs]\nintegration_branch = \"dev\"\nrelease_branch = \"main\"\n\n[release]\ntargets = [\"github\", \"npm\"]\n";

const DOCUMENTS: [&str; 6] = [
    "LICENSE",
    "SECURITY.md",
    "docs/security.md",
    "docs/install.md",
    "docs/limitations.md",
    "CONTRIBUTING.md",
];

/// A git repository in a temporary folder whose git calls ignore the
/// machine's global and system configuration.
struct Repo {
    dir: TempDir,
}

impl Repo {
    fn init() -> TestResult<Self> {
        let repo = Self {
            dir: tempfile::tempdir()?,
        };
        repo.git(&["init", "--quiet", "--initial-branch=main"])?;
        repo.git(&["config", "user.name", "eawf fixture"])?;
        repo.git(&["config", "user.email", ""])?;
        Ok(repo)
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn git(&self, args: &[&str]) -> TestResult<String> {
        let output = Command::new("git")
            .args(args)
            .current_dir(self.path())
            .env(
                "GIT_CONFIG_GLOBAL",
                self.path().join(".git/no-global-config"),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    }

    fn write(&self, path: &str, text: &str) -> TestResult {
        let file = self.path().join(path);
        if let Some(parent) = file.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(file, text)?;
        Ok(())
    }

    fn remove(&self, path: &str) -> TestResult {
        fs::remove_file(self.path().join(path))?;
        Ok(())
    }

    /// Commits every change and returns the new commit's id.
    fn commit(&self, message: &str) -> TestResult<String> {
        self.git(&["add", "--all"])?;
        self.git(&["commit", "--quiet", "--allow-empty", "-m", message])?;
        self.git(&["rev-parse", "HEAD"])
    }

    /// Points `origin/<branch>` at `commit`, as a fetch would.
    fn remote_branch(&self, branch: &str, commit: &str) -> TestResult {
        self.git(&[
            "update-ref",
            &format!("refs/remotes/origin/{branch}"),
            commit,
        ])?;
        Ok(())
    }
}

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// A repository whose head passes every check against [`Fake::green`]:
/// workspace version, changelog section, configuration, the six documents,
/// and `origin/dev` at the head.
fn ready() -> TestResult<(Repo, String)> {
    let repo = Repo::init()?;
    repo.write(
        "Cargo.toml",
        &format!("[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"{VERSION}\"\n"),
    )?;
    repo.write(
        "CHANGELOG.md",
        &format!("# Changelog\n\n## [Unreleased]\n\n## [{VERSION}]\n\n- First release.\n"),
    )?;
    repo.write(".ea/config.toml", CONFIG)?;
    for path in DOCUMENTS {
        repo.write(path, &fs::read_to_string(repository().join(path))?)?;
    }
    let sha = repo.commit("feat: first release")?;
    repo.remote_branch("dev", &sha)?;
    Ok((repo, sha))
}

/// A fake remote facts source.
#[derive(Default)]
struct Fake {
    releases: Vec<Release>,
    runs: Vec<CheckRun>,
    manifest: Option<GateManifest>,
    npm: Option<String>,
}

impl Fake {
    /// Facts under which every remote check passes for `sha`.
    fn green(repo: &Repo, sha: &str) -> TestResult<Self> {
        Ok(Self {
            runs: vec![run("gate-suite", "success")],
            manifest: Some(GateManifest {
                text: manifest_text(repo, sha, &PLATFORMS)?,
                attestation: Attestation::Verified,
            }),
            ..Self::default()
        })
    }
}

impl Facts for Fake {
    fn releases(&self) -> Result<Vec<Release>, FactsError> {
        Ok(self.releases.clone())
    }

    fn check_runs(&self, _sha: &str) -> Result<Vec<CheckRun>, FactsError> {
        Ok(self.runs.clone())
    }

    fn gate_manifest(&self, _sha: &str) -> Result<Option<GateManifest>, FactsError> {
        Ok(self.manifest.clone())
    }

    fn npm_integrity(
        &self,
        _package: &str,
        _version: &ReleaseVersion,
    ) -> Result<Option<String>, FactsError> {
        Ok(self.npm.clone())
    }
}

fn run(name: &str, conclusion: &str) -> CheckRun {
    CheckRun {
        name: name.to_owned(),
        conclusion: Some(conclusion.to_owned()),
    }
}

fn release(tag: &str, draft: bool) -> Release {
    Release {
        tag: tag.to_owned(),
        draft,
    }
}

/// The manifest text of `sha` whose artefacts are the npm platform tarballs
/// of `platforms`, named as `npm pack` names them.
fn manifest_text(repo: &Repo, sha: &str, platforms: &[Platform]) -> TestResult<String> {
    let tree = repo.git(&["rev-parse", &format!("{sha}^{{tree}}")])?;
    let artefacts: Vec<_> = platforms
        .iter()
        .map(|platform| {
            let package = platform.package.trim_start_matches('@').replace('/', "-");
            json!({
                "name": format!("{package}-{VERSION}.tgz"),
                "target": platform.triple,
                "bytes": 1024,
                "sha256": "b".repeat(64),
            })
        })
        .collect();
    Ok(json!({
        "schema": "eawf.release-manifest/1",
        "repository": "owner/name",
        "version": VERSION,
        "channel": "prerelease",
        "sha": sha,
        "tree": tree,
        "milestone": null,
        "seal_sha256": null,
        "gate": {"workflow": "gate.yaml", "run_id": 1, "run_attempt": 1},
        "artefacts": artefacts,
        "npm": [{
            "name": "@elementarno/eawf",
            "version": VERSION,
            "tarball": format!("elementarno-eawf-{VERSION}.tgz"),
            "integrity": INTEGRITY,
        }],
    })
    .to_string())
}

/// Runs the preflight on `sha` of `repo` as the release flow does: on the
/// extracted tree of the commit, with the configuration at that commit.
fn check_commit(repo: &Repo, sha: &str, facts: &Fake) -> TestResult<Vec<CheckResult>> {
    let tree = Tree::extract(repo.path(), sha)?;
    let config = RepoConfig::read(tree.path())?;
    let version = preflight::workspace_version(tree.path());
    let subject = Subject {
        repo: repo.path(),
        sha,
        tree: tree.path(),
        config: &config,
        version: &version,
    };
    Ok(preflight::run(&subject, facts)?)
}

fn outcome(checks: &[CheckResult], id: CheckId) -> TestResult<Outcome> {
    checks
        .iter()
        .find(|check| check.id == id)
        .map(|check| check.outcome.clone())
        .ok_or_else(|| format!("no {id} in the result").into())
}

/// Asserts that `id` failed with a reason containing `text`, that its line
/// reads `P<n> failed: <reason>` and that the result maps to exit 1.
fn assert_failed(checks: &[CheckResult], id: CheckId, text: &str) -> TestResult {
    let Outcome::Failed(reason) = outcome(checks, id)? else {
        return Err(format!("{id} did not fail: {checks:?}").into());
    };
    assert!(
        reason.contains(text),
        "{id} reason {reason:?} lacks {text:?}"
    );
    let line = checks
        .iter()
        .find(|check| check.id == id)
        .map(ToString::to_string)
        .unwrap_or_default();
    assert_eq!(line, format!("{id} failed: {reason}"));
    assert_eq!(preflight::exit_code(checks), 1);
    Ok(())
}

fn assert_passed(checks: &[CheckResult], id: CheckId) -> TestResult {
    assert_eq!(outcome(checks, id)?, Outcome::Passed, "{checks:?}");
    Ok(())
}

// Local checks: P1, P2, P7, P10.

#[test]
fn preflight_local_checks_all_pass_on_a_ready_commit_and_exit_0() -> TestResult {
    let (repo, sha) = ready()?;
    let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
    let ids: Vec<CheckId> = checks.iter().map(|check| check.id).collect();
    assert_eq!(
        ids,
        [
            CheckId::P1,
            CheckId::P2,
            CheckId::P3,
            CheckId::P4,
            CheckId::P5,
            CheckId::P6,
            CheckId::P7,
            CheckId::P8,
            CheckId::P10,
        ]
    );
    for check in &checks {
        assert_eq!(check.outcome, Outcome::Passed, "{check}");
        assert_eq!(check.to_string(), format!("{} passed", check.id));
    }
    assert_eq!(preflight::exit_code(&checks), 0);
    Ok(())
}

#[test]
fn preflight_local_checks_p1_refuses_a_version_already_released_on_its_line() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    facts.releases = vec![release(&format!("v{VERSION}"), false)];
    let checks = check_commit(&repo, &sha, &facts)?;
    assert_failed(&checks, CheckId::P1, &format!("released v{VERSION}"))
}

#[test]
fn preflight_local_checks_p1_refuses_a_version_below_a_release_of_its_line() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    facts.releases = vec![release("v0.1.0-dev.0", false), release("v0.1.0", false)];
    let checks = check_commit(&repo, &sha, &facts)?;
    assert_failed(&checks, CheckId::P1, "released v0.1.0")
}

#[test]
fn preflight_local_checks_p1_ignores_drafts_other_lines_and_other_tags() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    facts.releases = vec![
        release("v0.1.0-dev.0", false),
        release("v0.1.0", true),
        release("v0.2.0", false),
        release("v0.0.9", false),
        release("nightly", false),
    ];
    let checks = check_commit(&repo, &sha, &facts)?;
    assert_passed(&checks, CheckId::P1)
}

#[test]
fn preflight_local_checks_p1_refuses_a_version_that_does_not_parse() -> TestResult {
    let (repo, _) = ready()?;
    repo.write(
        "Cargo.toml",
        "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.1\"\n",
    )?;
    let sha = repo.commit("chore: break the version")?;
    repo.remote_branch("dev", &sha)?;
    let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
    assert_failed(&checks, CheckId::P1, "does not parse")?;
    for id in [CheckId::P2, CheckId::P7, CheckId::P8, CheckId::P10] {
        assert!(
            matches!(outcome(&checks, id)?, Outcome::Skipped(_)),
            "{id} ran without a version"
        );
    }
    Ok(())
}

#[test]
fn preflight_local_checks_workspace_version_names_each_missing_part() -> TestResult {
    let tree = tempfile::tempdir()?;
    assert!(matches!(
        preflight::workspace_version(tree.path()),
        Err(WorkspaceVersionError::Unreadable { .. })
    ));
    fs::write(tree.path().join("Cargo.toml"), "[workspace\n")?;
    assert!(matches!(
        preflight::workspace_version(tree.path()),
        Err(WorkspaceVersionError::NotToml(_))
    ));
    fs::write(
        tree.path().join("Cargo.toml"),
        "[package]\nversion = \"0.1.0\"\n",
    )?;
    assert!(matches!(
        preflight::workspace_version(tree.path()),
        Err(WorkspaceVersionError::Missing)
    ));
    fs::write(
        tree.path().join("Cargo.toml"),
        "[workspace.package]\nversion = \"v0.1.0\"\n",
    )?;
    assert!(matches!(
        preflight::workspace_version(tree.path()),
        Err(WorkspaceVersionError::Invalid(_))
    ));
    Ok(())
}

#[test]
fn preflight_local_checks_p2_refuses_a_missing_section() -> TestResult {
    let (repo, _) = ready()?;
    repo.write(
        "CHANGELOG.md",
        "# Changelog\n\n## [Unreleased]\n\n- Work.\n",
    )?;
    let sha = repo.commit("docs: drop the section")?;
    repo.remote_branch("dev", &sha)?;
    let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
    assert_failed(&checks, CheckId::P2, &format!("no ## [{VERSION}] section"))
}

#[test]
fn preflight_local_checks_p2_refuses_an_empty_section() -> TestResult {
    let (repo, _) = ready()?;
    repo.write(
        "CHANGELOG.md",
        &format!("# Changelog\n\n## [{VERSION}]\n\n  \n## [0.0.1]\n\n- Old.\n"),
    )?;
    let sha = repo.commit("docs: empty the section")?;
    repo.remote_branch("dev", &sha)?;
    let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
    assert_failed(&checks, CheckId::P2, "is empty")
}

#[test]
fn preflight_local_checks_p2_refuses_a_missing_changelog() -> TestResult {
    let (repo, _) = ready()?;
    repo.remove("CHANGELOG.md")?;
    let sha = repo.commit("docs: drop the changelog")?;
    repo.remote_branch("dev", &sha)?;
    let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
    assert_failed(&checks, CheckId::P2, "CHANGELOG.md cannot be read")
}

#[test]
fn preflight_local_checks_changelog_section_ends_at_the_next_heading() -> TestResult {
    let version: ReleaseVersion = "0.1.0".parse()?;
    let text = "# Changelog\n\n## [0.1.0] - 2026-12-18\n\n### Added\n\n- One.\n## [0.1.0-dev.1]\n\n- Two.\n";
    assert_eq!(
        preflight::changelog_section(text, &version),
        Some("\n### Added\n\n- One.\n")
    );
    let last: ReleaseVersion = "0.1.0-dev.1".parse()?;
    assert_eq!(
        preflight::changelog_section(text, &last),
        Some("\n- Two.\n")
    );
    // A heading of a longer version is another section.
    let other: ReleaseVersion = "0.1.0-dev".parse()?;
    assert_eq!(preflight::changelog_section(text, &other), None);
    assert_eq!(preflight::changelog_section("", &version), None);
    Ok(())
}

#[test]
fn preflight_local_checks_p7_passes_a_tag_at_l_and_refuses_a_tag_elsewhere() -> TestResult {
    let (repo, first) = ready()?;
    let tag = format!("v{VERSION}");
    repo.git(&["tag", &tag, &first])?;
    let checks = check_commit(&repo, &first, &Fake::green(&repo, &first)?)?;
    assert_passed(&checks, CheckId::P7)?;

    let second = repo.commit("fix: a later commit")?;
    repo.remote_branch("dev", &second)?;
    let checks = check_commit(&repo, &second, &Fake::green(&repo, &second)?)?;
    assert_failed(
        &checks,
        CheckId::P7,
        &format!("tag {tag} points at {first}"),
    )
}

#[test]
fn preflight_local_checks_p7_reads_an_annotated_tag_as_its_commit() -> TestResult {
    let (repo, first) = ready()?;
    let tag = format!("v{VERSION}");
    repo.git(&["tag", "--annotate", "--message", "release", &tag, &first])?;
    let checks = check_commit(&repo, &first, &Fake::green(&repo, &first)?)?;
    assert_passed(&checks, CheckId::P7)
}

#[test]
fn preflight_local_checks_p10_refuses_a_commit_without_the_licence() -> TestResult {
    let (repo, _) = ready()?;
    repo.remove("LICENSE")?;
    let sha = repo.commit("chore: drop the licence")?;
    repo.remote_branch("dev", &sha)?;
    let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
    assert_failed(&checks, CheckId::P10, "item 1 (LICENSE)")
}

#[test]
fn preflight_local_checks_read_the_commit_not_the_working_tree() -> TestResult {
    let (repo, sha) = ready()?;
    // An uncommitted edit that would fail P2 and P10 changes nothing.
    repo.remove("LICENSE")?;
    repo.write("CHANGELOG.md", "# Changelog\n")?;
    let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
    assert_eq!(preflight::exit_code(&checks), 0, "{checks:?}");
    Ok(())
}

#[test]
fn preflight_local_checks_skip_the_hosted_checks_for_a_tag_only_repository() -> TestResult {
    let (repo, _) = ready()?;
    repo.write(
        ".ea/config.toml",
        "schema_version = \"2.0\"\n\n[vcs]\nintegration_branch = \"dev\"\n\n[release]\ntargets = [\"tag\"]\n",
    )?;
    let sha = repo.commit("chore: release by tag")?;
    repo.remote_branch("dev", &sha)?;
    let checks = check_commit(&repo, &sha, &Fake::default())?;
    for id in [CheckId::P5, CheckId::P6, CheckId::P8, CheckId::P10] {
        assert!(
            matches!(outcome(&checks, id)?, Outcome::Skipped(_)),
            "{id} ran for target tag"
        );
    }
    assert_eq!(preflight::exit_code(&checks), 0, "{checks:?}");
    Ok(())
}

// Remote checks: P5, P6, P8.

#[test]
fn preflight_remote_checks_p5_ignores_a_later_red_nightly_run() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    facts.runs = vec![
        run("gate-linux", "success"),
        run("gate-suite", "success"),
        run("nightly-linux", "failure"),
        run("nightly-mutants", "failure"),
    ];
    let checks = check_commit(&repo, &sha, &facts)?;
    assert_passed(&checks, CheckId::P5)
}

#[test]
fn preflight_remote_checks_p5_refuses_a_green_nightly_without_the_gate() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    facts.runs = vec![run("nightly-linux", "success"), run("gate-ok", "success")];
    let checks = check_commit(&repo, &sha, &facts)?;
    assert_failed(
        &checks,
        CheckId::P5,
        &format!("no gate-suite check run on {sha}"),
    )
}

#[test]
fn preflight_remote_checks_p5_refuses_a_failed_or_pending_gate_suite() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    facts.runs = vec![
        run("gate-suite", "failure"),
        CheckRun {
            name: "gate-suite".to_owned(),
            conclusion: None,
        },
    ];
    let checks = check_commit(&repo, &sha, &facts)?;
    assert_failed(&checks, CheckId::P5, "(seen: failure, pending)")
}

#[test]
fn preflight_remote_checks_p6_refuses_a_missing_manifest() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    facts.manifest = None;
    let checks = check_commit(&repo, &sha, &facts)?;
    assert_failed(&checks, CheckId::P6, &format!("dist-{sha}"))
}

#[test]
fn preflight_remote_checks_p6_refuses_an_unverified_attestation() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    if let Some(manifest) = facts.manifest.as_mut() {
        manifest.attestation = Attestation::Refused("no matching attestation".to_owned());
    }
    let checks = check_commit(&repo, &sha, &facts)?;
    assert_failed(&checks, CheckId::P6, "no matching attestation")
}

#[test]
fn preflight_remote_checks_p6_refuses_a_manifest_missing_a_platform() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    let three = &PLATFORMS[..3];
    facts.manifest = Some(GateManifest {
        text: manifest_text(&repo, &sha, three)?,
        attestation: Attestation::Verified,
    });
    let checks = check_commit(&repo, &sha, &facts)?;
    assert_failed(
        &checks,
        CheckId::P6,
        "lists no artefact for x86_64-pc-windows-msvc",
    )
}

#[test]
fn preflight_remote_checks_p6_refuses_a_manifest_of_another_commit() -> TestResult {
    let (repo, first) = ready()?;
    let second = repo.commit("fix: a later commit")?;
    repo.remote_branch("dev", &second)?;
    let mut facts = Fake::green(&repo, &second)?;
    facts.manifest = Some(GateManifest {
        text: manifest_text(&repo, &first, &PLATFORMS)?,
        attestation: Attestation::Verified,
    });
    let checks = check_commit(&repo, &second, &facts)?;
    assert_failed(
        &checks,
        CheckId::P6,
        &format!("is for {first}, not {second}"),
    )
}

#[test]
fn preflight_remote_checks_p6_refuses_a_manifest_that_does_not_parse() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    facts.manifest = Some(GateManifest {
        text: "{}".to_owned(),
        attestation: Attestation::Verified,
    });
    let checks = check_commit(&repo, &sha, &facts)?;
    assert_failed(&checks, CheckId::P6, "manifest_invalid")
}

#[test]
fn preflight_remote_checks_p8_passes_when_npm_serves_nothing_or_the_same_bytes() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    assert_passed(&check_commit(&repo, &sha, &facts)?, CheckId::P8)?;
    facts.npm = Some(INTEGRITY.to_owned());
    assert_passed(&check_commit(&repo, &sha, &facts)?, CheckId::P8)
}

#[test]
fn preflight_remote_checks_p8_refuses_another_integrity() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    facts.npm = Some("sha512-BBBB".to_owned());
    let checks = check_commit(&repo, &sha, &facts)?;
    assert_failed(
        &checks,
        CheckId::P8,
        &format!(
            "serves @elementarno/eawf@{VERSION} with sha512-BBBB, the manifest has {INTEGRITY}"
        ),
    )
}

#[test]
fn preflight_remote_checks_p8_refuses_a_served_version_without_a_manifest() -> TestResult {
    let (repo, sha) = ready()?;
    let mut facts = Fake::green(&repo, &sha)?;
    facts.manifest = None;
    facts.npm = Some(INTEGRITY.to_owned());
    let checks = check_commit(&repo, &sha, &facts)?;
    assert_failed(&checks, CheckId::P8, "no manifest to compare")
}

#[test]
fn preflight_remote_checks_p8_is_skipped_without_the_npm_target() -> TestResult {
    let (repo, _) = ready()?;
    repo.write(".ea/config.toml", &CONFIG.replace(", \"npm\"", ""))?;
    let sha = repo.commit("chore: github only")?;
    repo.remote_branch("dev", &sha)?;
    let mut facts = Fake::green(&repo, &sha)?;
    facts.npm = Some("sha512-BBBB".to_owned());
    let checks = check_commit(&repo, &sha, &facts)?;
    assert!(matches!(
        outcome(&checks, CheckId::P8)?,
        Outcome::Skipped(_)
    ));
    Ok(())
}

// Seal checks before and after seal files exist: P3 and P4.

#[test]
fn preflight_z5_seal_p3_passes_a_range_without_legacy_state() -> TestResult {
    let (repo, _) = ready()?;
    repo.write(".ea/rules.yaml", "rules: []\n")?;
    repo.write("AGENTS.override.md", "# Rules\n")?;
    let sha = repo.commit("feat: rules")?;
    repo.remote_branch("dev", &sha)?;
    let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
    assert_passed(&checks, CheckId::P3)
}

#[test]
fn preflight_z5_seal_p3_refuses_each_legacy_state_path_naming_the_first_commit() -> TestResult {
    for path in [
        "AGENTS.md",
        ".ea/config.yaml",
        ".ea/epoch2-opt-in.json",
        ".ea/store/events.jsonl",
        ".ea/indexes/tasks.json",
        ".ea/state.json",
    ] {
        let (repo, _) = ready()?;
        repo.write(path, "{}\n")?;
        let first = repo.commit("state: seal")?;
        repo.write(path, "{\"again\": true}\n")?;
        repo.commit("state: accept")?;
        let sha = repo.commit("fix: after")?;
        repo.remote_branch("dev", &sha)?;
        let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
        assert_failed(
            &checks,
            CheckId::P3,
            &format!(
                "commit {first} (state: seal) of the history of {sha} touches eawf 0.7.4 state: {path}"
            ),
        )?;
    }
    Ok(())
}

#[test]
fn preflight_z5_seal_p3_refuses_committed_generations_without_a_seal() -> TestResult {
    let (repo, _) = ready()?;
    repo.write(".ea/generations/0001/state.json", "{}\n")?;
    let sha = repo.commit("state: generation")?;
    repo.remote_branch("dev", &sha)?;
    let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
    assert_failed(&checks, CheckId::P3, "the tree holds .ea/generations/")
}

#[test]
fn preflight_z5_seal_p3_reads_only_the_range_after_the_previous_release_tag() -> TestResult {
    let (repo, _) = ready()?;
    repo.write(".ea/config.yaml", "old: true\n")?;
    repo.commit("state: old")?;
    repo.remove(".ea/config.yaml")?;
    let released = repo.commit("chore: drop the old state")?;
    repo.git(&["tag", "v0.0.9", &released])?;
    repo.git(&["tag", "not-a-version", "HEAD~2"])?;
    let sha = repo.commit("feat: next")?;
    repo.remote_branch("dev", &sha)?;
    let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
    assert_passed(&checks, CheckId::P3)?;

    // A tag at L itself is not the previous release: the range stays the
    // whole history, which holds the old state commit.
    repo.git(&["tag", "--delete", "v0.0.9"])?;
    repo.git(&["tag", "v0.0.9", &sha])?;
    let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
    assert_failed(&checks, CheckId::P3, "(state: old)")
}

#[test]
fn preflight_z5_seal_p3_refuses_two_commits_touching_ea_once_seals_exist() -> TestResult {
    let (repo, base) = ready()?;
    repo.git(&["tag", "v0.0.9", &base])?;
    repo.write(".ea/state/MLS-0200.json", "{}\n")?;
    let seal = repo.commit("state: seal MLS-0200 for review")?;
    repo.remote_branch("dev", &seal)?;
    let checks = check_commit(&repo, &seal, &Fake::green(&repo, &seal)?)?;
    assert_passed(&checks, CheckId::P3)?;

    repo.write(".ea/rules.yaml", "rules: []\n")?;
    let late = repo.commit("fix: touch the state after the seal")?;
    repo.remote_branch("dev", &late)?;
    let checks = check_commit(&repo, &late, &Fake::green(&repo, &late)?)?;
    assert_failed(
        &checks,
        CheckId::P3,
        &format!(
            "2 commits of the range v0.0.9..{late} touch .ea/, expected exactly one, the seal commit: {seal}, {late}"
        ),
    )
}

#[test]
fn preflight_z5_seal_p4_anchors_on_the_pr_head() -> TestResult {
    let (repo, parent) = ready()?;
    let head = repo.commit("feat: the reviewed head")?;
    repo.remote_branch("dev", &head)?;
    let checks = check_commit(&repo, &head, &Fake::green(&repo, &head)?)?;
    assert_passed(&checks, CheckId::P4)?;

    // The integration branch has not reached the head: no seal commit
    // exists, so the head itself is A, and it is not on origin/dev.
    repo.remote_branch("dev", &parent)?;
    let checks = check_commit(&repo, &head, &Fake::green(&repo, &head)?)?;
    assert_failed(
        &checks,
        CheckId::P4,
        &format!("A {head} is not reachable from origin/dev"),
    )
}

#[test]
fn preflight_z5_seal_p4_anchors_on_the_seal_commit_once_seals_exist() -> TestResult {
    let (repo, _) = ready()?;
    repo.write(".ea/state/MLS-0200.json", "{}\n")?;
    let seal = repo.commit("state: seal MLS-0200 for review")?;
    let fix = repo.commit("fix: a review finding")?;
    repo.remote_branch("dev", &seal)?;
    let checks = check_commit(&repo, &fix, &Fake::green(&repo, &fix)?)?;
    assert_failed(
        &checks,
        CheckId::P4,
        &format!("L {fix} is not on origin/dev"),
    )?;
    repo.remote_branch("dev", &fix)?;
    let checks = check_commit(&repo, &fix, &Fake::green(&repo, &fix)?)?;
    assert_passed(&checks, CheckId::P4)
}

#[test]
fn preflight_z5_seal_p4_refuses_a_missing_integration_ref() -> TestResult {
    let (repo, sha) = ready()?;
    repo.git(&["update-ref", "-d", "refs/remotes/origin/dev"])?;
    let checks = check_commit(&repo, &sha, &Fake::green(&repo, &sha)?)?;
    assert_failed(&checks, CheckId::P4, "origin/dev is not a known ref")
}

#[test]
fn preflight_z5_seal_p4_checks_the_release_branch_for_a_stable_version() -> TestResult {
    let (repo, _) = ready()?;
    repo.write(
        "Cargo.toml",
        "[workspace]\nmembers = []\n\n[workspace.package]\nversion = \"0.1.0\"\n",
    )?;
    let sha = repo.commit("chore: stable")?;
    repo.remote_branch("dev", &sha)?;
    let checks = check_commit(&repo, &sha, &Fake::default())?;
    assert_failed(&checks, CheckId::P4, "origin/main is not a known ref")?;

    repo.git(&["checkout", "--quiet", "--orphan", "other"])?;
    let diverged = repo.commit("chore: unrelated")?;
    repo.remote_branch("main", &diverged)?;
    let checks = check_commit(&repo, &sha, &Fake::default())?;
    assert_failed(
        &checks,
        CheckId::P4,
        &format!("origin/main is not an ancestor of L {sha}"),
    )?;

    repo.remote_branch("main", &format!("{sha}~1"))?;
    let checks = check_commit(&repo, &sha, &Fake::default())?;
    assert_passed(&checks, CheckId::P4)
}
