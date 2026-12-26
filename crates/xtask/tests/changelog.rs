//! The shape of `CHANGELOG.md`: it records only this repository's releases,
//! starting at the 0.1 line, and points at the earlier Python line in at
//! most one line without linking the private repository that holds it.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use regex::Regex;

/// A heading from the 0.7 changelog of the Python line, which the first
/// commit of this repository carried.
const OLD_SECTION_HEADING: &str = "## [0.7.4] - 2026-11-17";

fn changelog() -> Result<String> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../CHANGELOG.md");
    fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
}

/// The problems that keep `text` from holding only sections of the 0.1 line
/// and Unreleased, each naming its line; empty when the shape holds.
fn new_repository_violations(text: &str) -> Result<Vec<String>> {
    // A version of the 0.2 line or later, as `0.7.4`, `v0.6` or `0.10.0`;
    // the dot guard keeps `1.1.0` in a URL from reading as `1.0`.
    let old_version = Regex::new(r"(^|[^0-9.])v?0\.([2-9]|[1-9][0-9]+)(\.|[^0-9]|$)")?;
    let mut violations = Vec::new();
    if !text
        .lines()
        .next()
        .is_some_and(|line| line.starts_with("# "))
    {
        violations.push("line 1: the file does not start with a `# ` title".to_owned());
    }
    let first_section = text.lines().find(|line| line.starts_with("## "));
    if !first_section.is_some_and(|line| line == "## [Unreleased]" || line == "## [0.1.0-dev.4]") {
        violations.push(format!(
            "the first `## ` heading is {first_section:?}, not `## [Unreleased]` or `## [0.1.0-dev.4]`"
        ));
    }
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        if let Some(rest) = line.strip_prefix("## [") {
            let name = rest.split(']').next().unwrap_or_default();
            if name != "Unreleased" && !name.starts_with("0.1.") {
                violations.push(format!(
                    "line {number}: section `{name}` is not of the 0.1 line"
                ));
            }
        }
        if old_version.is_match(line) {
            violations.push(format!(
                "line {number}: names a version before the 0.1 line: {line}"
            ));
        }
    }
    Ok(violations)
}

/// The problems with how `text` points at the earlier line: empty text, more
/// than one line naming it, or a URL into the private legacy repository.
fn legacy_violations(text: &str) -> Vec<String> {
    let mut violations = Vec::new();
    if text.trim().is_empty() {
        violations.push("the file is empty".to_owned());
    }
    let pointers: Vec<usize> = text
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            let lower = line.to_lowercase();
            lower.contains("legacy") || lower.contains("python")
        })
        .map(|(index, _)| index + 1)
        .collect();
    if pointers.len() > 1 {
        violations.push(format!("lines {pointers:?} each mention the legacy line"));
    }
    for (index, line) in text.lines().enumerate() {
        let names_url_to_legacy = line
            .split_whitespace()
            .any(|word| word.contains("://") && word.contains("eawf-legacy"));
        if names_url_to_legacy {
            violations.push(format!("line {}: links the legacy repository", index + 1));
        }
    }
    violations
}

#[test]
fn changelog_new_repository_only_holds_for_the_committed_file() -> Result<()> {
    assert_eq!(
        new_repository_violations(&changelog()?)?,
        Vec::<String>::new()
    );
    Ok(())
}

#[test]
fn changelog_new_repository_only_refuses_an_old_section() -> Result<()> {
    let text = format!("# Changelog\n\n## [Unreleased]\n\n{OLD_SECTION_HEADING}\n\n- An entry.\n");
    let violations = new_repository_violations(&text)?;
    assert_eq!(violations.len(), 2, "{violations:?}");
    assert!(
        violations
            .iter()
            .all(|violation| violation.starts_with("line 5:"))
    );
    Ok(())
}

#[test]
fn changelog_new_repository_only_refuses_an_old_first_section_and_a_missing_title() -> Result<()> {
    let violations = new_repository_violations(&format!("{OLD_SECTION_HEADING}\n"))?;
    assert_eq!(violations.len(), 4, "{violations:?}");
    Ok(())
}

#[test]
fn changelog_new_repository_only_refuses_an_old_version_in_prose() -> Result<()> {
    let text = "# Changelog\n\n## [Unreleased]\n\n- Reads trees written by v0.6 and 0.10.0.\n";
    assert_eq!(new_repository_violations(text)?.len(), 1);
    Ok(())
}

#[test]
fn changelog_new_repository_only_accepts_the_0_1_line_and_reference_urls() -> Result<()> {
    let text = "# Changelog\n\nBased on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).\n\n\
                ## [0.1.0-dev.4]\n\n- An entry.\n\n## [0.1.0-dev.3]\n\n- An entry.\n\n\
                ## [0.1.0-dev.2]\n\n- An entry.\n";
    assert_eq!(new_repository_violations(text)?, Vec::<String>::new());
    let stale = text.replacen("## [0.1.0-dev.4]\n\n- An entry.\n\n", "", 1);
    let violations = new_repository_violations(&stale)?;
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].contains("0.1.0-dev.3"), "{violations:?}");
    Ok(())
}

#[test]
fn changelog_no_legacy_url_holds_for_the_committed_file() -> Result<()> {
    assert_eq!(legacy_violations(&changelog()?), Vec::<String>::new());
    Ok(())
}

#[test]
fn changelog_no_legacy_url_refuses_an_empty_file() {
    assert_eq!(legacy_violations("").len(), 1);
    assert_eq!(legacy_violations(" \n\n").len(), 1);
}

#[test]
fn changelog_no_legacy_url_allows_one_pointer_and_refuses_a_second() {
    let one = "# Changelog\n\nThe earlier Python line keeps its own history.\n";
    assert_eq!(legacy_violations(one), Vec::<String>::new());
    let two = format!("{one}Legacy entries are not repeated here.\n");
    assert_eq!(legacy_violations(&two).len(), 1);
}

#[test]
fn changelog_no_legacy_url_refuses_a_link_to_the_legacy_repository() {
    let text =
        "# Changelog\n\nSee <https://github.com/example/eawf-legacy/blob/main/CHANGELOG.md>.\n";
    let violations = legacy_violations(text);
    assert_eq!(violations.len(), 1, "{violations:?}");
    assert!(violations[0].starts_with("line 3:"), "{violations:?}");
}
