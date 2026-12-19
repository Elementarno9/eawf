//! The repository's detect-secrets hook, run through pre-commit as a commit
//! runs it: with pattern detectors only, each detector's real-format token
//! is reported and no hex digest is, and with one entropy detector switched
//! on in a scratch copy the hex values are reported, which proves the quiet
//! result comes from the configuration and not from the fixtures.
//!
//! The tokens are joined at runtime by the `samples` module, so no
//! committed line reads as a credential.
//!
//! Linux only: the gate lane installs pre-commit on its Linux image alone.

#![cfg(target_os = "linux")]

mod common;
mod samples;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context, Result, bail, ensure};
use common::TempRepo;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Each pattern detector of the baseline and the secret type it reports.
const DETECTORS: [(&str, &str); 24] = [
    ("ArtifactoryDetector", "Artifactory Credentials"),
    ("AWSKeyDetector", "AWS Access Key"),
    (
        "AzureStorageKeyDetector",
        "Azure Storage Account access key",
    ),
    ("BasicAuthDetector", "Basic Auth Credentials"),
    ("CloudantDetector", "Cloudant Credentials"),
    ("DiscordBotTokenDetector", "Discord Bot Token"),
    ("GitHubTokenDetector", "GitHub Token"),
    ("GitLabTokenDetector", "GitLab Token"),
    ("IbmCloudIamDetector", "IBM Cloud IAM Key"),
    ("IbmCosHmacDetector", "IBM COS HMAC Credentials"),
    ("JwtTokenDetector", "JSON Web Token"),
    ("KeywordDetector", "Secret Keyword"),
    ("MailchimpDetector", "Mailchimp Access Key"),
    ("NpmDetector", "NPM tokens"),
    ("OpenAIDetector", "OpenAI Token"),
    ("PrivateKeyDetector", "Private Key"),
    ("PypiTokenDetector", "PyPI Token"),
    ("SendGridDetector", "SendGrid API Key"),
    ("SlackDetector", "Slack Token"),
    ("SoftlayerDetector", "SoftLayer Credentials"),
    ("SquareOAuthDetector", "Square OAuth Secret"),
    ("StripeDetector", "Stripe Access Key"),
    ("TelegramBotTokenDetector", "Telegram Bot Token"),
    ("TwilioKeyDetector", "Twilio API Key"),
];

/// The detector whose every hit is digits and dots: the stock filter that
/// drops a hit without a letter drops all of them, so through the hook it
/// never reports.
const LETTERLESS: &str = "IPPublicDetector";

const HEX_PLUGIN: &str = "HexHighEntropyString";
const ENTROPY_PLUGINS: [&str; 2] = [HEX_PLUGIN, "Base64HighEntropyString"];
const HEX_TYPE: &str = "Hex High Entropy String";
const HEX_FILE: &str = "hex.json";

/// A proxy nobody listens on. Several detectors verify a hit with its
/// provider and drop it when the provider rejects it, which a fixture token
/// always is; through this proxy every check fails to connect, the hit
/// stays unverified and is kept, and no token leaves the machine.
const DEAD_PROXY: &str = "http://127.0.0.1:9";

/// One reported secret.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Finding {
    kind: String,
    path: String,
    line: usize,
}

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Ten 40-hex and ten 64-hex values under the keys state rows used:
/// `head_sha` (40-hex), `digest` (`sha256:` prefixed) and `value` (both
/// lengths), one key per line.
fn hex_document() -> String {
    let mut rows = Vec::new();
    for n in 0..10 {
        let tree = &sha256_hex(&format!("tree-{n}"))[..40];
        let digest = sha256_hex(&format!("digest-{n}"));
        rows.push(format!(
            "  {{\n    \"head_sha\": \"{tree}\",\n    \"digest\": \"sha256:{digest}\"\n  }}"
        ));
        let value = if n % 2 == 1 {
            sha256_hex(&format!("value-{n}"))[..40].to_owned()
        } else {
            sha256_hex(&format!("value-{n}"))
        };
        rows.push(format!("  {{\n    \"value\": \"{value}\"\n  }}"));
    }
    format!("[\n{}\n]\n", rows.join(",\n"))
}

/// The line numbers of `document` whose key is one of `keys`.
fn lines_with_keys(document: &str, keys: &[&str]) -> BTreeSet<usize> {
    document
        .lines()
        .enumerate()
        .filter(|(_, line)| keys.iter().any(|key| line.contains(&format!("\"{key}\""))))
        .map(|(index, _)| index + 1)
        .collect()
}

/// Runs pre-commit in `repo`, as `pre_commit_command` sets it up.
///
/// # Errors
///
/// Returns an error when pre-commit cannot start, for example because it
/// is not on PATH; there is no skip, so a gate run without it goes red.
fn pre_commit(repo: &TempRepo, args: &[&str], offline: bool) -> Result<Output> {
    pre_commit_command(repo, args, offline)
        .output()
        .context("start pre-commit")
}

/// The pre-commit call in `repo` with git's global and system
/// configuration ignored and no hook skipped; `offline` routes every
/// request to the dead proxy.
fn pre_commit_command(repo: &TempRepo, args: &[&str], offline: bool) -> Command {
    let mut command = Command::new("pre-commit");
    command
        .args(args)
        .current_dir(repo.path())
        .env(
            "GIT_CONFIG_GLOBAL",
            repo.path().join(".git/no-global-config"),
        )
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("SKIP");
    if offline {
        for name in [
            "HTTPS_PROXY",
            "HTTP_PROXY",
            "ALL_PROXY",
            "https_proxy",
            "http_proxy",
            "all_proxy",
        ] {
            command.env(name, DEAD_PROXY);
        }
        command.env_remove("NO_PROXY").env_remove("no_proxy");
    }
    command
}

/// A repository holding `config` and `baseline` as its pre-commit
/// configuration, one `tokens/<detector>.txt` per token sample and the hex
/// document, all staged, with the hook environments installed.
fn scratch_repo(config: &str, baseline: &str) -> Result<TempRepo> {
    let repo = TempRepo::init()?;
    fs::write(repo.path().join(".pre-commit-config.yaml"), config)?;
    fs::write(repo.path().join(".secrets.baseline"), baseline)?;
    fs::create_dir(repo.path().join("tokens"))?;
    for (detector, token) in samples::tokens() {
        fs::write(
            repo.path().join(format!("tokens/{detector}.txt")),
            format!("{token}\n"),
        )?;
    }
    fs::write(repo.path().join(HEX_FILE), hex_document())?;
    repo.git(&["add", "--all"])?;
    // Installing may download the hook on a cold cache, so it runs before
    // the offline runs.
    let install = pre_commit(&repo, &["install-hooks", "--color=never"], false)?;
    ensure!(
        install.status.success(),
        "pre-commit install-hooks failed: {}",
        String::from_utf8_lossy(&install.stderr)
    );
    Ok(repo)
}

/// Runs the detect-secrets hook over `files` and returns its exit status
/// and findings.
fn detect_secrets(repo: &TempRepo, files: &[String]) -> Result<(Option<i32>, Vec<Finding>)> {
    let mut args = vec!["run", "--color=never", "detect-secrets", "--files"];
    args.extend(files.iter().map(String::as_str));
    let output = pre_commit(repo, &args, true)?;
    let text = String::from_utf8(output.stdout)?;
    let mut findings = Vec::new();
    let mut kind = None;
    for line in text.lines().map(str::trim) {
        if let Some(found) = line.strip_prefix("Secret Type:") {
            kind = Some(found.trim().to_owned());
        } else if let Some(location) = line.strip_prefix("Location:") {
            let (path, number) = location
                .trim()
                .rsplit_once(':')
                .context("a location of the form path:line")?;
            findings.push(Finding {
                kind: kind.take().context("a location after its secret type")?,
                path: path.to_owned(),
                line: number.parse()?,
            });
        }
    }
    Ok((output.status.code(), findings))
}

#[test]
fn secret_scan_config_flags_each_detector_token_and_no_hex_digest() -> Result<()> {
    let root = workspace_root()?;
    let config = fs::read_to_string(root.join(".pre-commit-config.yaml"))?;
    let baseline = fs::read_to_string(root.join(".secrets.baseline"))?;

    // The fixtures cover exactly the pattern detectors the baseline
    // enables; an entropy detector switched on must fail on the hex
    // values below, not here.
    let plugins: BTreeSet<String> = serde_json::from_str::<Value>(&baseline)?["plugins_used"]
        .as_array()
        .context("the baseline lists its plugins")?
        .iter()
        .filter_map(|plugin| plugin["name"].as_str().map(str::to_owned))
        .filter(|name| !ENTROPY_PLUGINS.contains(&name.as_str()))
        .collect();
    let fixtures: BTreeSet<String> = samples::tokens()
        .into_iter()
        .map(|(detector, _)| detector.to_owned())
        .collect();
    let mut expected: BTreeSet<String> = DETECTORS
        .iter()
        .map(|(name, _)| (*name).to_owned())
        .collect();
    expected.insert(LETTERLESS.to_owned());
    assert_eq!(plugins, expected);
    assert_eq!(fixtures, expected);

    let repo = scratch_repo(&config, &baseline)?;
    let mut files: Vec<String> = fixtures
        .iter()
        .map(|name| format!("tokens/{name}.txt"))
        .collect();
    files.push(HEX_FILE.to_owned());
    let (status, findings) = detect_secrets(&repo, &files)?;

    assert_eq!(status, Some(1));
    for (detector, kind) in DETECTORS {
        let path = format!("tokens/{detector}.txt");
        let own: Vec<&Finding> = findings
            .iter()
            .filter(|finding| finding.path == path && finding.kind == kind)
            .collect();
        assert_eq!(own.len(), 1, "{detector} reports its token once");
        assert_eq!(own[0].line, 1, "{detector}");
    }
    let letterless = format!("tokens/{LETTERLESS}.txt");
    assert!(findings.iter().all(|finding| finding.path != letterless));
    assert!(findings.iter().all(|finding| finding.path != HEX_FILE));
    Ok(())
}

#[test]
fn secret_scan_config_entropy_on_scratch_copy_flags_hex_values() -> Result<()> {
    let root = workspace_root()?;
    let config = fs::read_to_string(root.join(".pre-commit-config.yaml"))?;
    let baseline = fs::read_to_string(root.join(".secrets.baseline"))?;

    // detect-secrets takes its plugin set from the baseline, so switching
    // the detector on takes both the argument and the baseline entry.
    let disable = format!("--disable-plugin, {HEX_PLUGIN}, ");
    ensure!(config.contains(&disable), "the hook disables {HEX_PLUGIN}");
    let scratch_config = config.replace(&disable, "");
    let mut scratch_baseline: Value = serde_json::from_str(&baseline)?;
    scratch_baseline["plugins_used"]
        .as_array_mut()
        .context("the baseline lists its plugins")?
        .push(serde_json::json!({ "name": HEX_PLUGIN, "limit": 3.0 }));

    let repo = scratch_repo(
        &scratch_config,
        &serde_json::to_string_pretty(&scratch_baseline)?,
    )?;
    let (status, findings) = detect_secrets(&repo, &[HEX_FILE.to_owned()])?;

    assert_eq!(status, Some(1));
    assert!(
        findings
            .iter()
            .all(|finding| finding.kind == HEX_TYPE && finding.path == HEX_FILE)
    );
    let flagged: BTreeSet<usize> = findings.iter().map(|finding| finding.line).collect();
    let document = hex_document();
    assert_eq!(flagged, lines_with_keys(&document, &["head_sha", "value"]));
    assert!(flagged.is_disjoint(&lines_with_keys(&document, &["digest"])));
    Ok(())
}

#[test]
fn secret_scan_config_fails_hard_when_pre_commit_is_not_on_path() -> Result<()> {
    let repo = TempRepo::init()?;
    let empty = tempfile::tempdir()?;
    let mut command = pre_commit_command(&repo, &["--version"], false);
    command.env("PATH", empty.path());
    match command.output() {
        Ok(output) => bail!("pre-commit started from an empty PATH: {}", output.status),
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
    }
    Ok(())
}
