//! The scan job of `ci.yaml` and the pre-commit install of the gate lane.
//!
//! `scan` runs on every pull request event, state-only heads included: the
//! identity gate and leak scan through `just scan`, then the pinned
//! detect-secrets hook through pre-commit, both over base...head, and
//! `ci-ok` fails unless it succeeded. The step scripts are taken from the
//! YAML and run with bash on fixture repositories: the `just scan` step
//! with a stand-in `just` that calls the xtask binary, the detect-secrets
//! step with the real pre-commit (Linux only, the one gate image that
//! installs it).
//!
//! Leak-shaped literals are joined from parts and the token samples come
//! from the `samples` module, so this file holds no line that reads as a
//! leak or a secret.

#[cfg(unix)]
mod common;
#[cfg(target_os = "linux")]
mod samples;

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use regex::Regex;
use saphyr::{LoadableYamlNode, YamlOwned};

#[cfg(unix)]
use anyhow::ensure;
#[cfg(unix)]
use common::TempRepo;
#[cfg(unix)]
use std::process::{Command, Output};

/// The checkout ref of every pull request job.
const HEAD_REF: &str = "${{ github.event.pull_request.head.sha }}";

const SCAN_RUN: &str = "just scan --base \"$BASE_SHA\" --head \"$HEAD_SHA\"";
const DETECT_SECRETS_RUN: &str =
    "pre-commit run detect-secrets --from-ref \"$BASE_SHA\" --to-ref \"$HEAD_SHA\"";

/// The longest the scan job may run; spec 05 gives the lane 2 minutes.
const SCAN_TIMEOUT_MINUTES: i64 = 5;

/// A commit identity the identity gate accepts.
#[cfg(unix)]
const NOREPLY: &str = "12345+fixture@users.noreply.github.com";

/// A proxy nobody listens on, so a detector that verifies a hit with its
/// provider fails to connect, keeps the hit and sends no token anywhere.
#[cfg(target_os = "linux")]
const DEAD_PROXY: &str = "http://127.0.0.1:9";

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

/// The parsed workflow `.github/workflows/<name>`.
fn workflow(name: &str) -> Result<YamlOwned> {
    let path = workspace_root()?.join(".github/workflows").join(name);
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    YamlOwned::load_from_str(&text)?
        .into_iter()
        .next()
        .with_context(|| format!("{name} holds a YAML document"))
}

fn job<'a>(workflow: &'a YamlOwned, name: &str) -> Result<&'a YamlOwned> {
    workflow
        .as_mapping_get("jobs")
        .and_then(|jobs| jobs.as_mapping_get(name))
        .with_context(|| format!("the workflow has job {name}"))
}

/// The string at `key` of the mapping `node`.
fn text<'a>(node: &'a YamlOwned, key: &str) -> Option<&'a str> {
    node.as_mapping_get(key).and_then(YamlOwned::as_str)
}

fn steps(job: &YamlOwned) -> Result<&[YamlOwned]> {
    job.as_mapping_get("steps")
        .and_then(YamlOwned::as_sequence)
        .map(Vec::as_slice)
        .context("the job has a steps list")
}

/// The position of the step of `job` named `name`.
fn step_index(job: &YamlOwned, name: &str) -> Result<usize> {
    steps(job)?
        .iter()
        .position(|step| text(step, "name") == Some(name))
        .with_context(|| format!("the job has a step named {name}"))
}

fn step<'a>(job: &'a YamlOwned, name: &str) -> Result<&'a YamlOwned> {
    Ok(&steps(job)?[step_index(job, name)?])
}

/// The `run:` script of the step of `job` named `name`.
fn script<'a>(job: &'a YamlOwned, name: &str) -> Result<&'a str> {
    text(step(job, name)?, "run").with_context(|| format!("step {name} has a run script"))
}

/// The version of the `pipx install pre-commit==<version>` script of the
/// step named `pre-commit`, which must pin an exact release.
fn pre_commit_pin(job: &YamlOwned) -> Result<&str> {
    let install = script(job, "pre-commit")?;
    let pinned = Regex::new(r"^pipx install pre-commit==(\d+\.\d+\.\d+)$")?;
    Ok(pinned
        .captures(install)
        .and_then(|found| found.get(1))
        .with_context(|| format!("{install:?} pins an exact pre-commit release"))?
        .as_str())
}

/// The jobs `job` needs: `needs` is a string or a list.
fn needs(job: &YamlOwned) -> Vec<&str> {
    match job.as_mapping_get("needs") {
        Some(node) => node.as_str().map_or_else(
            || {
                node.as_sequence()
                    .map(|list| list.iter().filter_map(YamlOwned::as_str).collect())
                    .unwrap_or_default()
            },
            |name| vec![name],
        ),
        None => Vec::new(),
    }
}

/// Runs `script` with bash in `cwd` as the runner's `shell: bash` does,
/// with git's global and system configuration ignored, `bin` ahead of PATH
/// when given, and `env` on top. Every variable `declared` names must be in
/// `env`, so a renamed variable fails here instead of reading as empty.
#[cfg(unix)]
fn run_script(
    script: &str,
    cwd: &Path,
    bin: Option<&Path>,
    declared: &[&str],
    env: &[(&str, &str)],
) -> Result<Output> {
    for key in declared {
        ensure!(
            env.iter().any(|(name, _)| name == key),
            "the step reads {key}, which the test does not set"
        );
    }
    let mut path: Vec<std::path::PathBuf> = bin.map(Path::to_path_buf).into_iter().collect();
    path.extend(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    ));
    Command::new("bash")
        .args(["--noprofile", "--norc", "-eo", "pipefail", "-c", script])
        .current_dir(cwd)
        .env("PATH", std::env::join_paths(path)?)
        .env("GIT_CONFIG_GLOBAL", cwd.join(".git/no-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("SKIP")
        .env_remove("EAWF_LEAK_DENY_SHA256")
        .envs(env.iter().copied())
        .output()
        .context("start bash")
}

/// The variables the step `name` of `job` declares, with the job's own.
#[cfg(unix)]
fn declared<'a>(job: &'a YamlOwned, name: &str) -> Result<Vec<&'a str>> {
    let mut keys = Vec::new();
    for node in [job, step(job, name)?] {
        if let Some(env) = node.as_mapping_get("env").and_then(YamlOwned::as_mapping) {
            for key in env.keys() {
                keys.push(key.as_str().context("an env name is a string")?);
            }
        }
    }
    Ok(keys)
}

/// Writes `files` into `repo`, commits them as `email` and returns the new
/// commit.
#[cfg(unix)]
fn commit(repo: &TempRepo, files: &[(&str, &str)], email: &str) -> Result<String> {
    for (path, content) in files {
        let full = repo.path().join(path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(full, content)?;
    }
    repo.git(&["add", "--all"])?;
    let identity = format!("user.email={email}");
    repo.git(&[
        "-c",
        &identity,
        "commit",
        "--quiet",
        "--allow-empty",
        "--message",
        "fixture",
    ])?;
    Ok(repo.git(&["rev-parse", "HEAD"])?.trim().to_owned())
}

#[test]
fn ci_scan_job_shape_runs_on_every_pull_request_with_read_only_contents() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let scan = job(&ci, "scan")?;
    // Neither needs nor if: a skipped scan would let a state-only head
    // carrying personal data through.
    assert!(scan.as_mapping_get("needs").is_none(), "scan has no needs");
    assert!(scan.as_mapping_get("if").is_none(), "scan has no if");

    let permissions = scan
        .as_mapping_get("permissions")
        .and_then(YamlOwned::as_mapping)
        .context("scan sets its permissions")?;
    assert_eq!(permissions.len(), 1, "scan holds one permission");
    assert_eq!(
        text(
            scan.as_mapping_get("permissions")
                .context("scan sets its permissions")?,
            "contents"
        ),
        Some("read")
    );

    let timeout = scan
        .as_mapping_get("timeout-minutes")
        .and_then(YamlOwned::as_integer)
        .context("scan sets a timeout in minutes")?;
    assert!(
        (1..=SCAN_TIMEOUT_MINUTES).contains(&timeout),
        "scan times out after {timeout} minutes"
    );

    let checkout = steps(scan)?
        .first()
        .filter(|step| text(step, "uses").is_some_and(|uses| uses.starts_with("actions/checkout@")))
        .context("scan checks out first")?;
    let with = checkout
        .as_mapping_get("with")
        .context("the checkout has inputs")?;
    assert_eq!(text(with, "ref"), Some(HEAD_REF), "scan reads the head");
    assert_eq!(
        with.as_mapping_get("fetch-depth")
            .and_then(YamlOwned::as_integer),
        Some(0),
        "scan reads the whole history of the range"
    );
    Ok(())
}

#[test]
fn ci_scan_job_shape_runs_the_identity_gate_and_detect_secrets_over_the_range() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let scan = job(&ci, "scan")?;
    let env = scan.as_mapping_get("env").context("scan has a job env")?;
    assert_eq!(
        text(env, "BASE_SHA"),
        Some("${{ github.event.pull_request.base.sha }}")
    );
    assert_eq!(text(env, "HEAD_SHA"), Some(HEAD_REF));

    // No --only: the identity gate and every leak kind run.
    assert_eq!(script(scan, "scan")?, SCAN_RUN);
    assert_eq!(script(scan, "detect-secrets")?, DETECT_SECRETS_RUN);
    pre_commit_pin(scan)?;
    assert!(step_index(scan, "pre-commit")? < step_index(scan, "detect-secrets")?);

    // pre-commit runs the hook pinned in the configuration at the head.
    let config = fs::read_to_string(workspace_root()?.join(".pre-commit-config.yaml"))?;
    let config = YamlOwned::load_from_str(&config)?
        .into_iter()
        .next()
        .context(".pre-commit-config.yaml holds a YAML document")?;
    let pinned = config
        .as_mapping_get("repos")
        .and_then(YamlOwned::as_sequence)
        .context("the configuration lists its repositories")?
        .iter()
        .filter(|repo| {
            repo.as_mapping_get("hooks")
                .and_then(YamlOwned::as_sequence)
                .is_some_and(|hooks| {
                    hooks
                        .iter()
                        .any(|hook| text(hook, "id") == Some("detect-secrets"))
                })
        })
        .filter_map(|repo| text(repo, "rev"))
        .collect::<Vec<_>>();
    let release = Regex::new(r"^v\d+\.\d+\.\d+$")?;
    assert!(
        pinned.len() == 1 && release.is_match(pinned[0]),
        "one detect-secrets hook pinned to a release: {pinned:?}"
    );
    Ok(())
}

#[test]
fn ci_scan_job_shape_ci_ok_needs_scan_and_fails_unless_it_succeeded() -> Result<()> {
    let ci = workflow("ci.yaml")?;
    let ok = job(&ci, "ci-ok")?;
    assert_eq!(text(ok, "if"), Some("always()"));
    assert!(needs(ok).contains(&"scan"), "ci-ok needs scan");

    #[cfg(unix)]
    {
        let verdict = script(ok, "verdict")?;
        let declared = declared(ok, "verdict")?;
        let scratch = tempfile::tempdir()?;
        for (scan, code) in [
            ("success", 0),
            ("failure", 1),
            ("cancelled", 1),
            ("skipped", 1),
        ] {
            let ran = run_script(
                verdict,
                scratch.path(),
                None,
                &declared,
                &[
                    ("CHANGES", "success"),
                    ("SCAN", scan),
                    ("FAST_LINUX", "skipped"),
                    ("FAST_WINDOWS", "skipped"),
                ],
            )?;
            assert_eq!(ran.status.code(), Some(code), "scan {scan}");
        }
    }
    Ok(())
}

/// The `just scan` step of the scan job, run over `base...head` of `repo`
/// with an empty deny-list secret, as a fork run or a repository without
/// the secret gets it.
#[cfg(unix)]
fn run_scan_step(repo: &TempRepo, base: &str, head: &str) -> Result<Output> {
    use std::os::unix::fs::PermissionsExt;

    let ci = workflow("ci.yaml")?;
    let scan = job(&ci, "scan")?;
    let bin = tempfile::tempdir()?;
    let just = bin.path().join("just");
    // The recipe is `cargo xtask scan "$@"`; the fixture repository has no
    // workspace, so the stand-in calls the built binary instead.
    fs::write(
        &just,
        "#!/usr/bin/env bash\n[ \"$1\" = scan ] || exit 2\nshift\nexec \"$XTASK_BIN\" scan \"$@\"\n",
    )?;
    fs::set_permissions(&just, fs::Permissions::from_mode(0o755))?;
    run_script(
        script(scan, "scan")?,
        repo.path(),
        Some(bin.path()),
        &declared(scan, "scan")?,
        &[
            ("CARGO_TERM_COLOR", "always"),
            ("BASE_SHA", base),
            ("HEAD_SHA", head),
            ("EAWF_LEAK_DENY_SHA256", ""),
            ("XTASK_BIN", env!("CARGO_BIN_EXE_xtask")),
        ],
    )
}

#[cfg(unix)]
#[test]
fn ci_scan_job_shape_scan_step_fails_a_state_only_range_with_a_personal_email() -> Result<()> {
    let personal = ["fixture.person", "@", "mail-box.co"].concat();
    let repo = TempRepo::init()?;
    let base = commit(&repo, &[("README.md", "fixture\n")], NOREPLY)?;
    let clean = commit(&repo, &[(".ea/profile.yaml", "a: 1\n")], NOREPLY)?;
    let leaked = commit(
        &repo,
        &[(".ea/profile.yaml", &format!("owner: {personal}\n"))],
        NOREPLY,
    )?;
    let identity = commit(&repo, &[], &personal)?;

    let ran = run_scan_step(&repo, &base, &clean)?;
    assert_eq!(
        ran.status.code(),
        Some(0),
        "a clean range passes without the deny-list secret: {}",
        String::from_utf8_lossy(&ran.stderr)
    );

    let ran = run_scan_step(&repo, &clean, &leaked)?;
    assert_eq!(ran.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(ran.stdout)?,
        ".ea/profile.yaml:1: personal_email\n"
    );

    let ran = run_scan_step(&repo, &leaked, &identity)?;
    assert_eq!(ran.status.code(), Some(1));
    assert_eq!(
        String::from_utf8(ran.stdout)?,
        format!("{identity}: identity\n")
    );
    Ok(())
}

/// The token sample of `detector`.
#[cfg(target_os = "linux")]
fn token(detector: &str) -> Result<String> {
    samples::tokens()
        .into_iter()
        .find_map(|(name, token)| (name == detector).then_some(token))
        .with_context(|| format!("a token sample for {detector}"))
}

#[cfg(target_os = "linux")]
#[test]
fn ci_scan_job_shape_detect_secrets_step_reports_only_secrets_added_in_the_range() -> Result<()> {
    let root = workspace_root()?;
    let repo = TempRepo::init()?;
    let base = commit(
        &repo,
        &[
            (
                ".pre-commit-config.yaml",
                &fs::read_to_string(root.join(".pre-commit-config.yaml"))?,
            ),
            (
                ".secrets.baseline",
                &fs::read_to_string(root.join(".secrets.baseline"))?,
            ),
            ("old.txt", &format!("{}\n", token("AWSKeyDetector")?)),
        ],
        NOREPLY,
    )?;
    let clean = commit(&repo, &[("notes.txt", "fixture\n")], NOREPLY)?;
    let added = commit(
        &repo,
        &[("new.txt", &format!("{}\n", token("GitHubTokenDetector")?))],
        NOREPLY,
    )?;

    // Installing may download the hook on a cold cache, so it runs before
    // the offline runs.
    let install = run_script(
        "pre-commit install-hooks --color=never",
        repo.path(),
        None,
        &[],
        &[],
    )?;
    ensure!(
        install.status.success(),
        "pre-commit install-hooks failed: {}",
        String::from_utf8_lossy(&install.stderr)
    );

    let ci = workflow("ci.yaml")?;
    let scan = job(&ci, "scan")?;
    let detect = script(scan, "detect-secrets")?;
    let declared = declared(scan, "detect-secrets")?;
    let run = |base: &str, head: &str| {
        let mut env = vec![
            ("CARGO_TERM_COLOR", "always"),
            ("BASE_SHA", base),
            ("HEAD_SHA", head),
        ];
        for proxy in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
            env.push((proxy, DEAD_PROXY));
        }
        run_script(detect, repo.path(), None, &declared, &env)
    };

    // old.txt holds a token, but it is outside the range.
    let ran = run(&base, &clean)?;
    assert_eq!(
        ran.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&ran.stdout)
    );

    let ran = run(&base, &added)?;
    assert_eq!(ran.status.code(), Some(1));
    let stdout = String::from_utf8(ran.stdout)?;
    assert!(stdout.contains("Secret Type: GitHub Token"), "{stdout}");
    let locations: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.trim().strip_prefix("Location:"))
        .map(str::trim)
        .collect();
    assert_eq!(locations, ["new.txt:1"]);
    Ok(())
}

#[test]
fn gate_linux_secret_scan_installs_pinned_pre_commit_before_the_suite() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    let linux = job(&gate, "gate-linux")?;
    assert_eq!(script(linux, "test")?, "just test-all");
    assert!(step_index(linux, "pre-commit")? < step_index(linux, "test")?);

    // The gate lane and the scan job run the hook under one pre-commit.
    let ci = workflow("ci.yaml")?;
    assert_eq!(pre_commit_pin(linux)?, pre_commit_pin(job(&ci, "scan")?)?);
    Ok(())
}

#[test]
fn gate_linux_secret_scan_is_the_only_gate_os_installing_pre_commit() -> Result<()> {
    let gate = workflow("gate.yaml")?;
    for name in ["gate-macos", "gate-windows"] {
        for step in steps(job(&gate, name)?)? {
            let run = text(step, "run").unwrap_or_default();
            assert!(!run.contains("pre-commit"), "{name} installs pre-commit");
        }
    }
    Ok(())
}

#[test]
fn gate_linux_secret_scan_config_test_compiles_on_linux_only() -> Result<()> {
    let source = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/secret_scan_config.rs"),
    )?;
    let first_code = source
        .lines()
        .find(|line| !line.starts_with("//!") && !line.trim().is_empty())
        .context("the test has code")?;
    assert_eq!(first_code, "#![cfg(target_os = \"linux\")]");
    Ok(())
}
