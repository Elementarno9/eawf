use eawf_release::manifest::ManifestError;
use eawf_release::notes::{self, NotesError, WINDOWS_NOTICE};
use eawf_release::{ReleaseVersion, VersionError};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The notice as the Windows packaging contract words it.
const NOTICE: &str = "Eä binaries for Windows are not code-signed in 0.1.0. Their SHA-256 sums matched the release's sums file. Windows SmartScreen may warn when one first starts.";

const CHANGELOG: &str = "# Changelog\n\n## [Unreleased]\n\n- not yet\n\n## [0.1.0-dev.1] - 2026-12-18\n\n### Added\n\n- The release workflow.\n  Indented continuation.\n\n## [0.0.9]\n\n- older\n";

const SECTION: &str = "### Added\n\n- The release workflow.\n  Indented continuation.";

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn version(text: &str) -> Result<ReleaseVersion, VersionError> {
    text.parse()
}

fn manifest(version: &str, milestone: Value, seal: Value) -> serde_json::Result<Vec<u8>> {
    let value = json!({
        "schema": "eawf.release-manifest/1",
        "repository": "owner/name",
        "version": version,
        "channel": if version.contains('-') { "prerelease" } else { "stable" },
        "sha": "0123456789abcdef0123456789abcdef01234567",
        "tree": "89abcdef0123456789abcdef0123456789abcdef",
        "milestone": milestone,
        "seal_sha256": seal,
        "gate": {"workflow": "gate.yaml", "run_id": 12_345_678_901_u64, "run_attempt": 2},
        "artefacts": [],
        "npm": [],
    });
    let mut text = serde_json::to_string_pretty(&value)?;
    text.push('\n');
    Ok(text.into_bytes())
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[test]
fn release_notes_build_carries_the_section_the_notice_and_the_footer() -> TestResult {
    let manifest = manifest("0.1.0-dev.1", Value::Null, Value::Null)?;
    let built = notes::build(CHANGELOG, &version("0.1.0-dev.1")?, &manifest).expect("notes");
    let expected = format!(
        "{SECTION}\n\n### Windows\n\n{NOTICE}\n\nGate-Run: 12345678901\nManifest: sha256:{}\n",
        digest(&manifest)
    );
    assert_eq!(built, expected);
    Ok(())
}

#[test]
fn release_notes_build_notice_is_the_packaging_text_word_for_word() -> TestResult {
    assert_eq!(WINDOWS_NOTICE, NOTICE);
    Ok(())
}

#[test]
fn release_notes_build_adds_milestone_and_seal_lines_only_when_the_manifest_names_them()
-> TestResult {
    let seal = format!("sha256:{}", "a".repeat(64));
    let both = manifest("0.1.0-dev.1", json!("MLS-0200"), json!(seal))?;
    let built = notes::build(CHANGELOG, &version("0.1.0-dev.1")?, &both).expect("notes");
    let footer = format!(
        "\n\nMilestone: MLS-0200\nSeal-SHA256: {seal}\nGate-Run: 12345678901\nManifest: sha256:{}\n",
        digest(&both)
    );
    assert!(built.ends_with(&footer), "{built}");

    let milestone_only = manifest("0.1.0-dev.1", json!("MLS-0200"), Value::Null)?;
    let built = notes::build(CHANGELOG, &version("0.1.0-dev.1")?, &milestone_only).expect("notes");
    assert!(
        built.contains("\nMilestone: MLS-0200\nGate-Run: "),
        "{built}"
    );
    assert!(!built.contains("Seal-SHA256:"), "{built}");

    let neither = manifest("0.1.0-dev.1", Value::Null, Value::Null)?;
    let built = notes::build(CHANGELOG, &version("0.1.0-dev.1")?, &neither).expect("notes");
    assert!(!built.contains("Milestone:"), "{built}");
    assert!(!built.contains("Seal-SHA256:"), "{built}");
    Ok(())
}

#[test]
fn release_notes_build_digests_the_manifest_bytes_as_given() -> TestResult {
    let compact = serde_json::to_vec(
        &serde_json::from_slice::<Value>(&manifest("0.1.0-dev.1", Value::Null, Value::Null)?)
            .expect("json"),
    )
    .expect("serialises");
    let built = notes::build(CHANGELOG, &version("0.1.0-dev.1")?, &compact).expect("notes");
    assert!(
        built.ends_with(&format!("Manifest: sha256:{}\n", digest(&compact))),
        "{built}"
    );
    Ok(())
}

#[test]
fn release_notes_build_reads_a_last_section_without_a_trailing_newline() -> TestResult {
    let changelog = "## [0.1.0]\n- only line";
    let manifest = manifest("0.1.0", Value::Null, Value::Null)?;
    let built = notes::build(changelog, &version("0.1.0")?, &manifest).expect("notes");
    assert!(built.starts_with("- only line\n\n### Windows\n"), "{built}");
    Ok(())
}

#[test]
fn release_notes_build_refuses_a_missing_section_naming_the_version() -> TestResult {
    let manifest = manifest("0.1.0-dev.2", Value::Null, Value::Null)?;
    let error = notes::build(CHANGELOG, &version("0.1.0-dev.2")?, &manifest).expect_err("refused");
    assert!(
        matches!(&error, NotesError::SectionMissing { version } if version.to_string() == "0.1.0-dev.2"),
        "{error:?}"
    );
    assert!(error.to_string().contains("## [0.1.0-dev.2]"), "{error}");
    Ok(())
}

#[test]
fn release_notes_build_refuses_an_empty_changelog() -> TestResult {
    let manifest = manifest("0.1.0", Value::Null, Value::Null)?;
    let error = notes::build("", &version("0.1.0")?, &manifest).expect_err("refused");
    assert!(
        matches!(error, NotesError::SectionMissing { .. }),
        "{error:?}"
    );
    Ok(())
}

#[test]
fn release_notes_build_refuses_a_whitespace_only_section() -> TestResult {
    let changelog = "## [0.1.0]\n\n  \n\t\n## [0.0.9]\n- older\n";
    let manifest = manifest("0.1.0", Value::Null, Value::Null)?;
    let error = notes::build(changelog, &version("0.1.0")?, &manifest).expect_err("refused");
    assert!(
        matches!(&error, NotesError::SectionEmpty { version } if version.to_string() == "0.1.0"),
        "{error:?}"
    );
    Ok(())
}

#[test]
fn release_notes_build_refuses_a_manifest_of_another_version() -> TestResult {
    let manifest = manifest("0.0.9", Value::Null, Value::Null)?;
    let changelog = "## [0.1.0]\n- new\n## [0.0.9]\n- old\n";
    let error = notes::build(changelog, &version("0.1.0")?, &manifest).expect_err("refused");
    assert!(
        matches!(
            &error,
            NotesError::VersionMismatch { version, manifest }
                if version.to_string() == "0.1.0" && manifest.to_string() == "0.0.9"
        ),
        "{error:?}"
    );
    Ok(())
}

#[test]
fn release_notes_build_refuses_a_manifest_that_is_not_json_of_the_manifest_shape() -> TestResult {
    let mut value: Value =
        serde_json::from_slice(&manifest("0.1.0-dev.1", Value::Null, Value::Null)?).expect("json");
    value["extra"] = json!(1);
    let unknown_field = serde_json::to_vec(&value).expect("serialises");
    for bytes in [unknown_field, b"not json".to_vec(), Vec::new()] {
        let error = notes::build(CHANGELOG, &version("0.1.0-dev.1")?, &bytes).expect_err("refused");
        assert!(
            matches!(error, NotesError::Manifest(ManifestError::Json(_))),
            "{error:?}"
        );
    }
    Ok(())
}

#[test]
fn release_notes_build_refuses_a_manifest_whose_channel_disagrees_with_its_version() -> TestResult {
    let mut value: Value =
        serde_json::from_slice(&manifest("0.1.0-dev.1", Value::Null, Value::Null)?).expect("json");
    value["channel"] = json!("stable");
    let bytes = serde_json::to_vec(&value).expect("serialises");
    let error = notes::build(CHANGELOG, &version("0.1.0-dev.1")?, &bytes).expect_err("refused");
    assert!(
        matches!(
            error,
            NotesError::Manifest(ManifestError::ChannelMismatch { .. })
        ),
        "{error:?}"
    );
    Ok(())
}
