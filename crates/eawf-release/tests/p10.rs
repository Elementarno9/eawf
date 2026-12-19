use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use eawf_release::p10::{self, Item, P10Error, TELEMETRY_STATEMENT};
use eawf_release::{ReleaseVersion, VersionError};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The section "Windows" of `docs/install.md`, word for word as the
/// onboarding design fixes it.
const WINDOWS_SECTION: &str = "## Windows

Hub-launched Runs on Windows are on by default. Eä runs each worker in a Windows container with no administrator step. Know these limits before you use it:

- A worker can read your screen. The container needs the graphical subsystem for PowerShell, Node, git and the agent programs to start.
- A worker can read your user-level environment variables. Keep secrets out of them. `eawf doctor` warns about variable names that look like secrets; it never reads their values.
- Claude workers have no Bash tool and no Monitor tool. They use the PowerShell tool, because Git Bash does not start inside the container. Codex workers have their full tool set.
- Eä binaries for Windows are not code-signed in 0.1.0. Their SHA-256 sums matched the release's sums file. Windows SmartScreen may warn when one first starts.
- If Smart App Control is on, Windows blocks the unsigned binaries with no exception, and `install.ps1` stops and tells you.
- `install.ps1` installs into `%LOCALAPPDATA%\\Programs\\eawf\\` and adds that folder to your user `Path`. `eawf setup --uninstall` removes the entry.
";

/// The unsigned-binary notice of Windows packaging, word for word.
const UNSIGNED_NOTICE: &str = "Eä binaries for Windows are not code-signed in 0.1.0. Their SHA-256 sums matched the release's sums file. Windows SmartScreen may warn when one first starts.";

const DOCUMENTS: [&str; 6] = [
    "LICENSE",
    "SECURITY.md",
    "docs/security.md",
    "docs/install.md",
    "docs/limitations.md",
    "CONTRIBUTING.md",
];

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn workspace_version() -> Result<ReleaseVersion, VersionError> {
    env!("CARGO_PKG_VERSION").parse()
}

/// A tree holding copies of the repository's six documents, which passes
/// until a test changes one of them.
fn fixture() -> TestResult<TempDir> {
    let tree = tempfile::tempdir()?;
    fs::create_dir(tree.path().join("docs"))?;
    for path in DOCUMENTS {
        fs::copy(repository().join(path), tree.path().join(path))?;
    }
    p10::check(tree.path(), &workspace_version()?)?;
    Ok(tree)
}

fn rewrite(tree: &TempDir, path: &str, change: impl FnOnce(String) -> String) -> TestResult {
    let file = tree.path().join(path);
    let text = fs::read_to_string(&file)?;
    fs::write(&file, change(text))?;
    Ok(())
}

fn refusal(tree: &TempDir) -> TestResult<P10Error> {
    match p10::check(tree.path(), &workspace_version()?) {
        Ok(()) => Err("the checker accepted the tree".into()),
        Err(error) => Ok(error),
    }
}

fn assert_names_item(error: &P10Error, item: Item, label: &str) {
    assert_eq!(error.item(), item);
    assert!(
        error.to_string().contains(label),
        "{error} does not name {label}"
    );
}

#[test]
fn p10_repository_documents_pass_at_the_workspace_version() -> TestResult {
    p10::check(&repository(), &workspace_version()?)?;
    Ok(())
}

#[test]
fn p10_checker_refuses_a_license_whose_first_line_is_not_mit_license() -> TestResult {
    let tree = fixture()?;
    rewrite(&tree, "LICENSE", |text| {
        text.replacen("MIT License", "MIT Licence", 1)
    })?;
    let error = refusal(&tree)?;
    assert!(
        matches!(&error, P10Error::LicenseNotMit { first_line } if first_line == "MIT Licence")
    );
    assert_names_item(&error, Item::License, "item 1 (LICENSE)");
    Ok(())
}

#[test]
fn p10_checker_refuses_an_empty_license() -> TestResult {
    let tree = fixture()?;
    rewrite(&tree, "LICENSE", |_| String::new())?;
    let error = refusal(&tree)?;
    assert!(matches!(&error, P10Error::LicenseNotMit { first_line } if first_line.is_empty()));
    Ok(())
}

#[test]
fn p10_checker_refuses_an_address_in_security_policy_prose() -> TestResult {
    let tree = fixture()?;
    rewrite(&tree, "SECURITY.md", |text| {
        format!("{text}\nYou can also ping @maintainer in an issue.\n")
    })?;
    let error = refusal(&tree)?;
    let lines = fs::read_to_string(tree.path().join("SECURITY.md"))?
        .lines()
        .count();
    assert!(matches!(&error, P10Error::AddressInProse { line } if *line == lines));
    assert_names_item(&error, Item::SecurityPolicy, "item 2 (SECURITY.md)");
    Ok(())
}

#[test]
fn p10_checker_refuses_an_address_after_an_unclosed_backtick() -> TestResult {
    let tree = fixture()?;
    rewrite(&tree, "SECURITY.md", |text| {
        format!("{text}\nAn odd ``span` then ping @maintainer.\n")
    })?;
    assert!(matches!(refusal(&tree)?, P10Error::AddressInProse { .. }));
    Ok(())
}

#[test]
fn p10_checker_refuses_a_security_policy_without_the_advisory_link() -> TestResult {
    let tree = fixture()?;
    rewrite(&tree, "SECURITY.md", |text| {
        text.replace("/security/advisories/new", "/issues/new")
    })?;
    let error = refusal(&tree)?;
    assert!(matches!(error, P10Error::AdvisoryLinkMissing));
    assert_names_item(&error, Item::SecurityPolicy, "item 2 (SECURITY.md)");
    Ok(())
}

#[test]
fn p10_checker_accepts_an_at_sign_inside_code_spans_and_fences() -> TestResult {
    let tree = fixture()?;
    rewrite(&tree, "SECURITY.md", |text| {
        format!(
            "{text}\nInstall `npm install -g @elementarno/eawf` or ``a ` b @c``.\n\n```sh\nnpm install -g @elementarno/eawf@next\n```\n\n~~~\nnpm view @scope/pkg\n~~~\n"
        )
    })?;
    p10::check(tree.path(), &workspace_version()?)?;
    Ok(())
}

#[test]
fn p10_checker_refuses_a_telemetry_statement_changed_by_one_byte() -> TestResult {
    let tree = fixture()?;
    rewrite(&tree, "docs/security.md", |text| {
        assert!(text.contains(TELEMETRY_STATEMENT));
        text.replace("for 30 days.", "for 31 days.")
    })?;
    let error = refusal(&tree)?;
    assert!(matches!(error, P10Error::TelemetryStatementMissing));
    assert_names_item(&error, Item::SecurityDoc, "item 3 (docs/security.md)");
    Ok(())
}

#[test]
fn p10_checker_refuses_an_install_doc_without_an_uninstall_line() -> TestResult {
    let tree = fixture()?;
    rewrite(&tree, "docs/install.md", |text| {
        text.replace("## Uninstall\n", "### Uninstall\n")
    })?;
    let error = refusal(&tree)?;
    assert!(matches!(error, P10Error::UninstallMissing));
    assert_names_item(&error, Item::InstallDoc, "item 4 (docs/install.md)");
    Ok(())
}

#[test]
fn p10_checker_refuses_limitations_reviewed_for_another_version() -> TestResult {
    let tree = fixture()?;
    let version = workspace_version()?;
    rewrite(&tree, "docs/limitations.md", |text| {
        text.replacen(
            &format!("Reviewed for {version}"),
            "Reviewed for 0.1.0-dev.0",
            1,
        )
    })?;
    let error = refusal(&tree)?;
    assert!(matches!(
        &error,
        P10Error::LimitationsNotReviewed { expected, first_line }
            if *expected == format!("Reviewed for {version}") && first_line == "Reviewed for 0.1.0-dev.0"
    ));
    assert_names_item(&error, Item::Limitations, "item 5 (docs/limitations.md)");
    Ok(())
}

#[test]
fn p10_checker_refuses_limitations_checked_against_a_later_version() -> TestResult {
    let tree = fixture()?;
    let later: ReleaseVersion = "99.0.0".parse()?;
    let error = p10::check(tree.path(), &later).err();
    assert!(matches!(
        error,
        Some(P10Error::LimitationsNotReviewed { .. })
    ));
    Ok(())
}

#[test]
fn p10_checker_refuses_a_contributing_guide_without_cargo_xtask() -> TestResult {
    let tree = fixture()?;
    rewrite(&tree, "CONTRIBUTING.md", |text| {
        text.replace("cargo xtask", "cargo run -p xtask --")
    })?;
    let error = refusal(&tree)?;
    assert!(matches!(
        error,
        P10Error::ContributingIncomplete {
            text: "cargo xtask"
        }
    ));
    assert_names_item(&error, Item::Contributing, "item 6 (CONTRIBUTING.md)");
    Ok(())
}

#[test]
fn p10_checker_refuses_a_contributing_guide_without_just_test() -> TestResult {
    let tree = fixture()?;
    rewrite(&tree, "CONTRIBUTING.md", |text| {
        text.replace("just test", "just check")
    })?;
    assert!(matches!(
        refusal(&tree)?,
        P10Error::ContributingIncomplete { text: "just test" }
    ));
    Ok(())
}

#[test]
fn p10_checker_refuses_a_missing_document_naming_its_item() -> TestResult {
    let tree = fixture()?;
    fs::remove_file(tree.path().join("docs/security.md"))?;
    let error = refusal(&tree)?;
    assert!(matches!(
        error,
        P10Error::Unreadable {
            item: Item::SecurityDoc,
            ..
        }
    ));
    assert_names_item(&error, Item::SecurityDoc, "item 3 (docs/security.md)");
    Ok(())
}

#[test]
fn p10_checker_refuses_a_document_that_is_not_utf8() -> TestResult {
    let tree = fixture()?;
    fs::write(tree.path().join("CONTRIBUTING.md"), [0xff, 0xfe, b'x'])?;
    assert!(matches!(
        refusal(&tree)?,
        P10Error::Unreadable {
            item: Item::Contributing,
            ..
        }
    ));
    Ok(())
}

#[test]
fn install_doc_windows_section_matches_the_design_and_names_the_install_paths() -> TestResult {
    let install = fs::read_to_string(repository().join("docs/install.md"))?;
    assert!(
        install.contains(WINDOWS_SECTION),
        "the Windows section differs"
    );
    let fourth = WINDOWS_SECTION
        .lines()
        .filter(|line| line.starts_with("- "))
        .nth(3)
        .ok_or("no fourth bullet")?;
    assert!(fourth.starts_with(&format!("- {UNSIGNED_NOTICE}")));
    for text in [
        "install.sh",
        "install.ps1",
        "npm install -g @elementarno/eawf",
        "cargo install --locked --path crates/eawf-cli",
        "`latest`",
        "`next`",
        "--channel next",
        "SHA256SUMS",
        "sha256sum",
        "gh attestation verify",
    ] {
        assert!(install.contains(text), "docs/install.md lacks {text:?}");
    }
    Ok(())
}
