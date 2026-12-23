//! The exact pre-release version this tree ships as: the workspace version
//! every member inherits, the version `eawf --version` prints, and the
//! release text the gate and release jobs read for it.

use std::fs;
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, ensure};
use eawf_release::ReleaseVersion;
use eawf_release::preflight::changelog_section;

const VERSION: &str = "0.1.0-dev.4";

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
}

/// The problems that keep `root` from carrying exactly [`VERSION`] as the
/// workspace version, and each of `members` (name and manifest text) from
/// inheriting it; empty when both hold.
fn version_violations(root: &str, members: &[(String, String)]) -> Result<Vec<String>> {
    let mut violations = Vec::new();
    let root: toml::Table = root.parse().context("parse the root Cargo.toml")?;
    let version = root
        .get("workspace")
        .and_then(|workspace| workspace.get("package"))
        .and_then(|package| package.get("version"))
        .and_then(toml::Value::as_str);
    if version != Some(VERSION) {
        violations.push(format!(
            "the workspace version is {version:?}, not {VERSION:?}"
        ));
    }
    for (name, manifest) in members {
        let manifest: toml::Table = manifest
            .parse()
            .with_context(|| format!("parse the Cargo.toml of {name}"))?;
        let inherits = manifest
            .get("package")
            .and_then(|package| package.get("version"))
            .and_then(|version| version.get("workspace"))
            .and_then(toml::Value::as_bool)
            == Some(true);
        if !inherits {
            violations.push(format!("{name} does not inherit the workspace version"));
        }
    }
    Ok(violations)
}

/// The problems that keep `changelog` from holding a non-empty
/// `## [VERSION]` section and `limitations` from starting with
/// `Reviewed for VERSION`; empty when both hold.
fn release_text_violations(changelog: &str, limitations: &str) -> Result<Vec<String>> {
    let version: ReleaseVersion = VERSION.parse()?;
    let mut violations = Vec::new();
    match changelog_section(changelog, &version) {
        None => violations.push(format!("CHANGELOG.md has no ## [{VERSION}] section")),
        Some(body) if body.trim().is_empty() => {
            violations.push(format!(
                "the ## [{VERSION}] section of CHANGELOG.md is empty"
            ));
        }
        Some(_) => {}
    }
    let first = limitations.lines().next();
    let expected = format!("Reviewed for {VERSION}");
    if first != Some(expected.as_str()) {
        violations.push(format!(
            "line 1 of docs/limitations.md is {first:?}, not {expected:?}"
        ));
    }
    Ok(violations)
}

/// Every member manifest under `crates/`, as name and text.
fn member_manifests(root: &Path) -> Result<Vec<(String, String)>> {
    let mut members = Vec::new();
    for entry in fs::read_dir(root.join("crates"))? {
        let path = entry?.path().join("Cargo.toml");
        if path.is_file() {
            let name = path
                .parent()
                .and_then(Path::file_name)
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            members.push((name, read(&path)?));
        }
    }
    members.sort();
    Ok(members)
}

#[test]
fn workspace_version_is_dev4_in_the_root_and_every_member() -> Result<()> {
    let root = workspace_root()?;
    let members = member_manifests(root)?;
    ensure!(!members.is_empty(), "no member manifest under crates/");
    assert_eq!(
        version_violations(&read(&root.join("Cargo.toml"))?, &members)?,
        Vec::<String>::new()
    );
    Ok(())
}

#[test]
fn workspace_version_is_dev4_in_eawf_version_output() -> Result<()> {
    // The workspace test build already linked `eawf` with the features it
    // resolves; a `cargo run -p eawf-cli` would resolve them per package
    // and recompile much of the tree inside this test.
    let folder = Path::new(env!("CARGO_BIN_EXE_xtask"))
        .parent()
        .context("the xtask binary sits in a profile folder")?;
    let eawf = eawf_testkit::binary::sibling("eawf", folder).context("build eawf")?;
    let output = Command::new(&eawf)
        .arg("--version")
        .output()
        .with_context(|| format!("start {}", eawf.display()))?;
    ensure!(
        output.status.success(),
        "eawf --version exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout)?;
    assert!(
        stdout.lines().any(|line| line.contains(VERSION)),
        "eawf --version printed {stdout:?}"
    );
    Ok(())
}

#[test]
fn workspace_version_is_dev4_refuses_another_version_and_a_pinned_member() -> Result<()> {
    let root = "[workspace.package]\nversion = \"0.1.0-dev.1\"\n";
    let members = [
        (
            "inherits".to_owned(),
            "[package]\nname = \"a\"\nversion.workspace = true\n".to_owned(),
        ),
        (
            "pinned".to_owned(),
            format!("[package]\nname = \"b\"\nversion = \"{VERSION}\"\n"),
        ),
    ];
    let violations = version_violations(root, &members)?;
    assert_eq!(violations.len(), 2, "{violations:?}");
    assert!(
        violations[0].contains("is Some(\"0.1.0-dev.1\")"),
        "{violations:?}"
    );
    assert!(violations[1].starts_with("pinned "), "{violations:?}");
    assert_eq!(version_violations("[workspace]\n", &[])?.len(), 1);
    Ok(())
}

#[test]
fn release_text_dev4_holds_for_the_committed_files() -> Result<()> {
    let root = workspace_root()?;
    assert_eq!(
        release_text_violations(
            &read(&root.join("CHANGELOG.md"))?,
            &read(&root.join("docs/limitations.md"))?
        )?,
        Vec::<String>::new()
    );
    Ok(())
}

#[test]
fn release_text_dev4_refuses_an_empty_section_and_a_stale_review_line() -> Result<()> {
    let empty = format!("# Changelog\n\n## [{VERSION}]\n\n  \n## [0.1.0-dev.0]\n\n- Older.\n");
    let violations = release_text_violations(&empty, "Reviewed for 0.1.0-dev.0\n")?;
    assert_eq!(violations.len(), 2, "{violations:?}");
    assert!(violations[0].contains("is empty"), "{violations:?}");
    assert!(violations[1].starts_with("line 1 "), "{violations:?}");
    Ok(())
}

#[test]
fn release_text_dev4_refuses_a_missing_section_and_an_empty_limitations_page() -> Result<()> {
    let unreleased = "# Changelog\n\n## [Unreleased]\n\n- Work.\n";
    let violations = release_text_violations(unreleased, "")?;
    assert_eq!(violations.len(), 2, "{violations:?}");
    assert!(violations[0].contains("no ## ["), "{violations:?}");
    let section = format!("# Changelog\n\n## [{VERSION}]\n\n- One line.\n");
    assert_eq!(
        release_text_violations(&section, &format!("Reviewed for {VERSION}"))?,
        Vec::<String>::new()
    );
    Ok(())
}
