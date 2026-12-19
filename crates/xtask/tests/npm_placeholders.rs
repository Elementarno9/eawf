//! Tests of the `0.0.0` placeholder packages under `npm/placeholders/`, which
//! the owner publishes once by hand so npm can bind a trusted publisher to
//! each platform package name before the first real release.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use eawf_release::PLATFORMS;
use serde_json::{Map, Value, json};

const SCOPE_PREFIX: &str = "@elementarno/eawf-";
const REPOSITORY_URL: &str = "git+https://github.com/Elementarno9/eawf.git";

/// The only keys a placeholder `package.json` may carry. An allowlist rather
/// than a denylist, because npm runs or links content through many keys
/// (`bin`, `scripts`, `directories`, `main`, `man`, the dependency maps).
const ALLOWED_KEYS: [&str; 7] = [
    "name",
    "version",
    "description",
    "license",
    "repository",
    "os",
    "cpu",
];

fn placeholders() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../npm/placeholders")
}

fn entry_names(dir: &Path) -> Result<BTreeSet<String>> {
    fs::read_dir(dir)
        .with_context(|| format!("reading {}", dir.display()))?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect()
}

fn manifest(suffix: &str) -> Result<Map<String, Value>> {
    let path = placeholders().join(suffix).join("package.json");
    let text = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("{} is not a JSON object", path.display()))
}

fn suffixes() -> Vec<&'static str> {
    PLATFORMS
        .iter()
        .map(|platform| {
            platform
                .package
                .strip_prefix(SCOPE_PREFIX)
                .unwrap_or(platform.package)
        })
        .collect()
}

#[test]
fn npm_placeholders_hold_one_folder_per_platform_map_row() -> Result<()> {
    let expected: BTreeSet<String> = suffixes().into_iter().map(str::to_owned).collect();
    assert_eq!(expected.len(), PLATFORMS.len());
    assert_eq!(entry_names(&placeholders())?, expected);
    for platform in &PLATFORMS {
        assert_eq!(
            platform.package,
            format!("{SCOPE_PREFIX}{}-{}", platform.os, platform.cpu)
        );
    }
    Ok(())
}

#[test]
fn npm_placeholders_hold_only_package_json_and_readme() -> Result<()> {
    let expected: BTreeSet<String> = ["README.md", "package.json"]
        .into_iter()
        .map(str::to_owned)
        .collect();
    for suffix in suffixes() {
        assert_eq!(
            entry_names(&placeholders().join(suffix))?,
            expected,
            "{suffix}"
        );
    }
    Ok(())
}

#[test]
fn npm_placeholders_carry_the_platform_map_name_os_and_cpu_at_0_0_0() -> Result<()> {
    for (platform, suffix) in PLATFORMS.iter().zip(suffixes()) {
        let manifest = manifest(suffix)?;
        assert_eq!(
            manifest.get("name"),
            Some(&json!(platform.package)),
            "{suffix}"
        );
        assert_eq!(manifest.get("version"), Some(&json!("0.0.0")), "{suffix}");
        assert_eq!(manifest.get("license"), Some(&json!("MIT")), "{suffix}");
        assert_eq!(manifest.get("os"), Some(&json!([platform.os])), "{suffix}");
        assert_eq!(
            manifest.get("cpu"),
            Some(&json!([platform.cpu])),
            "{suffix}"
        );
        assert_eq!(
            manifest.get("repository"),
            Some(&json!({ "type": "git", "url": REPOSITORY_URL })),
            "{suffix}"
        );
    }
    Ok(())
}

#[test]
fn npm_placeholders_carry_nothing_npm_installs_or_runs() -> Result<()> {
    let allowed: BTreeSet<&str> = ALLOWED_KEYS.into_iter().collect();
    for suffix in suffixes() {
        let manifest = manifest(suffix)?;
        let extra: Vec<&str> = manifest
            .keys()
            .map(String::as_str)
            .filter(|key| !allowed.contains(key))
            .collect();
        assert!(extra.is_empty(), "{suffix} carries {extra:?}");
    }
    Ok(())
}

#[test]
fn npm_placeholders_readmes_say_the_real_package_ships_from_0_1_0_dev_1() -> Result<()> {
    for (platform, suffix) in PLATFORMS.iter().zip(suffixes()) {
        let path = placeholders().join(suffix).join("README.md");
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        assert!(text.contains(platform.package), "{suffix}");
        assert!(text.contains("placeholder"), "{suffix}");
        assert!(text.contains("0.1.0-dev.1"), "{suffix}");
    }
    Ok(())
}
