//! The workspace lint policy: the root lint tables, the clippy
//! configuration, and the one crate where code may opt out of the
//! compiler's memory-safety checks. The clippy checks build fixture crates
//! outside the workspace in a temporary folder, so they see what the pinned
//! clippy makes of the root tables as written.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};

use anyhow::{Context, Result, ensure};
use regex::Regex;
use serde_json::Value;

/// The rustc lint table the workspace pins.
const RUST_LINTS: [(&str, &str); 1] = [("unsafe_code", "forbid")];

/// The clippy lints the workspace denies.
const CLIPPY_LINTS: [&str; 9] = [
    "unwrap_used",
    "expect_used",
    "panic",
    "todo",
    "dbg_macro",
    "await_holding_lock",
    "wildcard_enum_match_arm",
    "match_wildcard_for_single_variants",
    "disallowed_methods",
];

/// The member that may lower `unsafe_code` to deny and allow it per item.
const PLATFORM: &str = "eawf-platform";

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
}

fn read_toml(path: &Path) -> Result<toml::Table> {
    toml::from_str(&read(path)?).with_context(|| format!("parse {}", path.display()))
}

fn table<'a>(value: &'a toml::Table, path: &[&str]) -> Result<&'a toml::Table> {
    let mut current = value;
    for key in path {
        current = current
            .get(*key)
            .and_then(toml::Value::as_table)
            .with_context(|| format!("table {} exists", path.join(".")))?;
    }
    Ok(current)
}

/// Cuts the `[workspace.lints.*]` tables out of the root manifest text,
/// comments and all, so the fixture sees exactly what the workspace sees.
fn root_lint_tables(manifest: &str) -> Result<String> {
    let mut inside = false;
    let mut tables = String::new();
    for line in manifest.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            inside = trimmed.starts_with("[workspace.lints.");
        }
        if inside {
            tables.push_str(line);
            tables.push('\n');
        }
    }
    for header in ["[workspace.lints.rust]", "[workspace.lints.clippy]"] {
        ensure!(
            tables.lines().any(|line| line.trim() == header),
            "the root manifest holds {header}"
        );
    }
    Ok(tables)
}

/// The outcome of one clippy run over a fixture crate.
struct ClippyRun {
    status: ExitStatus,
    /// The lint codes of every warning and error clippy reported.
    codes: BTreeSet<String>,
}

/// Copies the fixture crate `name` into a temporary folder, gives it a
/// manifest made of a package table and `lint_tables`, copies the root
/// `clippy.toml` and `rust-toolchain.toml` beside it, and runs clippy over
/// all its targets with warnings denied, in a target folder of its own.
///
/// # Errors
///
/// Returns an error when a file cannot be copied or written, cargo cannot
/// start, or clippy prints a line that is not JSON.
fn clippy_fixture(name: &str, lint_tables: &str) -> Result<ClippyRun> {
    let root = workspace_root()?;
    let fixture = root.join("crates/xtask/tests/fixtures/lints").join(name);
    let dir = tempfile::tempdir().context("create the temporary folder")?;
    let crate_dir = dir.path().join(name);
    fs::create_dir_all(crate_dir.join("src"))?;
    fs::copy(fixture.join("src/lib.rs"), crate_dir.join("src/lib.rs"))?;
    for file in ["clippy.toml", "rust-toolchain.toml"] {
        fs::copy(root.join(file), crate_dir.join(file))?;
    }
    let manifest = format!(
        "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n\
         [lints]\nworkspace = true\n\n[workspace]\n\n{lint_tables}"
    );
    fs::write(crate_dir.join("Cargo.toml"), manifest)?;

    let output = cargo(&crate_dir)
        .args([
            "clippy",
            "--offline",
            "--all-targets",
            "--message-format=json",
        ])
        .args(["--", "-D", "warnings"])
        .env("CARGO_TARGET_DIR", dir.path().join("target"))
        .output()
        .context("start cargo clippy")?;
    let mut codes = BTreeSet::new();
    for line in String::from_utf8(output.stdout)?.lines() {
        let message: Value = serde_json::from_str(line).context("clippy prints JSON lines")?;
        if message.get("reason").and_then(Value::as_str) != Some("compiler-message") {
            continue;
        }
        let diagnostic = message.get("message");
        let level = diagnostic
            .and_then(|m| m.get("level"))
            .and_then(Value::as_str);
        if !matches!(level, Some("warning" | "error")) {
            continue;
        }
        if let Some(code) = diagnostic
            .and_then(|m| m.get("code"))
            .and_then(|c| c.get("code"))
            .and_then(Value::as_str)
        {
            codes.insert(code.to_owned());
        }
    }
    Ok(ClippyRun {
        status: output.status,
        codes,
    })
}

fn cargo(cwd: &Path) -> Command {
    let mut command = Command::new(std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into()));
    command.current_dir(cwd);
    command
}

fn set<'a>(names: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    names.into_iter().map(str::to_owned).collect()
}

#[test]
fn lint_names_known_to_the_pinned_clippy() -> Result<()> {
    let root = workspace_root()?;
    let toolchain = read_toml(&root.join("rust-toolchain.toml"))?;
    let channel = table(&toolchain, &["toolchain"])?
        .get("channel")
        .and_then(toml::Value::as_str)
        .context("rust-toolchain.toml pins a channel")?;
    let minor = channel.split('.').nth(1).context("the channel is X.Y.Z")?;
    let version = cargo(root).args(["clippy", "--version"]).output()?;
    ensure!(version.status.success(), "cargo clippy --version failed");
    let version = String::from_utf8(version.stdout)?;
    assert!(
        version.starts_with(&format!("clippy 0.1.{minor} ")),
        "clippy of {channel}, found {version}"
    );

    let tables = root_lint_tables(&read(&root.join("Cargo.toml"))?)?;
    let clean = clippy_fixture("clean", &tables)?;
    assert!(
        clean.status.success() && clean.codes.is_empty(),
        "clippy refused the root lint tables: {:?}",
        clean.codes
    );

    // A renamed or unknown lint name only warns, and those two warnings
    // ignore `-D warnings`, so clippy still exits 0: the names are proven
    // by the absence of the warnings above, not by the exit status.
    let misnamed =
        format!("{tables}cyclomatic_complexity = \"deny\"\nwildcard_enum_match_arms = \"deny\"\n");
    let misnamed = clippy_fixture("clean", &misnamed)?;
    assert!(misnamed.status.success());
    // E0602 is the code of an unknown lint named on the command line,
    // which is how cargo passes the [lints] tables.
    assert_eq!(misnamed.codes, set(["E0602", "renamed_and_removed_lints"]));
    Ok(())
}

#[test]
fn clippy_fires_on_fixture_naming_unwrap_todo_and_exit() -> Result<()> {
    let root = workspace_root()?;
    let manifest = read_toml(&root.join("Cargo.toml"))?;
    let rust = table(&manifest, &["workspace", "lints", "rust"])?;
    let expected_rust: toml::Table = RUST_LINTS
        .iter()
        .map(|(name, level)| ((*name).to_owned(), toml::Value::from(*level)))
        .collect();
    assert_eq!(rust, &expected_rust);
    let clippy = table(&manifest, &["workspace", "lints", "clippy"])?;
    let expected_clippy: toml::Table = CLIPPY_LINTS
        .iter()
        .map(|name| ((*name).to_owned(), toml::Value::from("deny")))
        .collect();
    assert_eq!(clippy, &expected_clippy);

    let config = read_toml(&root.join("clippy.toml"))?;
    for key in ["allow-unwrap-in-tests", "allow-expect-in-tests"] {
        assert_eq!(
            config.get(key).and_then(toml::Value::as_bool),
            Some(true),
            "clippy.toml sets {key}"
        );
    }
    let disallowed: Vec<&str> = config
        .get("disallowed-methods")
        .and_then(toml::Value::as_array)
        .context("clippy.toml lists disallowed-methods")?
        .iter()
        .filter_map(|entry| match entry {
            toml::Value::String(path) => Some(path.as_str()),
            toml::Value::Table(fields) => fields.get("path").and_then(toml::Value::as_str),
            toml::Value::Integer(_)
            | toml::Value::Float(_)
            | toml::Value::Boolean(_)
            | toml::Value::Datetime(_)
            | toml::Value::Array(_) => None,
        })
        .collect();
    assert!(disallowed.contains(&"std::process::exit"));

    let tables = root_lint_tables(&read(&root.join("Cargo.toml"))?)?;
    let defect = clippy_fixture("defect", &tables)?;
    assert!(!defect.status.success());
    assert_eq!(
        defect.codes,
        set([
            "clippy::unwrap_used",
            "clippy::todo",
            "clippy::disallowed_methods"
        ])
    );
    Ok(())
}

/// The keyword, spelled so that this file does not hold it.
fn keyword() -> String {
    ["un", "safe"].concat()
}

/// Lists, relative to `crates`, every `.rs` file below it that holds the
/// keyword as a whole word outside the platform crate.
///
/// # Errors
///
/// Returns an error when a folder or file cannot be read.
fn keyword_outside_platform(crates: &Path) -> Result<Vec<PathBuf>> {
    let word = Regex::new(&format!(r"(?-u:\b){}(?-u:\b)", keyword()))?;
    let mut found = Vec::new();
    let mut queue = vec![crates.to_path_buf()];
    while let Some(dir) = queue.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                queue.push(path);
            } else if path.extension().is_some_and(|ext| ext == "rs")
                && word.is_match(&read(&path)?)
            {
                let relative = path.strip_prefix(crates)?.to_path_buf();
                if !relative.starts_with(PLATFORM) {
                    found.push(relative);
                }
            }
        }
    }
    found.sort();
    Ok(found)
}

#[test]
fn unsafe_confined_to_eawf_platform() -> Result<()> {
    let root = workspace_root()?;
    let crates = root.join("crates");
    assert_eq!(keyword_outside_platform(&crates)?, Vec::<PathBuf>::new());

    let fixture = tempfile::tempdir()?;
    let sources = [
        (
            "eawf-model/src/lib.rs",
            format!("pub fn f() {{ {} {{}} }}\n", keyword()),
        ),
        (
            "eawf-model/src/clean.rs",
            "#![forbid(unsafe_code)]\n".to_owned(),
        ),
        (
            "eawf-platform/src/lib.rs",
            format!("{} fn g() {{}}\n", keyword()),
        ),
    ];
    for (path, text) in &sources {
        let path = fixture.path().join(path);
        fs::create_dir_all(path.parent().context("a fixture file has a folder")?)?;
        fs::write(path, text)?;
    }
    assert_eq!(
        keyword_outside_platform(fixture.path())?,
        vec![PathBuf::from("eawf-model/src/lib.rs")]
    );

    let manifest = read_toml(&root.join("Cargo.toml"))?;
    let workspace_lints = table(&manifest, &["workspace", "lints"])?;
    assert_eq!(
        table(workspace_lints, &["rust"])?
            .get("unsafe_code")
            .and_then(toml::Value::as_str),
        Some("forbid")
    );
    let mut members = 0;
    for entry in fs::read_dir(&crates)? {
        let dir = entry?.path();
        let member_manifest = dir.join("Cargo.toml");
        if !member_manifest.is_file() {
            continue;
        }
        members += 1;
        let name = dir
            .file_name()
            .and_then(|name| name.to_str())
            .context("a member folder has a UTF-8 name")?;
        let lints = table(&read_toml(&member_manifest)?, &["lints"])?.clone();
        if name == PLATFORM {
            let mut expected = workspace_lints.clone();
            let rust = expected
                .get_mut("rust")
                .and_then(toml::Value::as_table_mut)
                .context("the workspace has a rust lint table")?;
            rust.insert("unsafe_code".to_owned(), toml::Value::from("deny"));
            assert_eq!(lints, expected, "{name} lint tables");
        } else {
            let inherit: toml::Table = [("workspace".to_owned(), toml::Value::from(true))]
                .into_iter()
                .collect();
            assert_eq!(lints, inherit, "{name} inherits the workspace lints only");
        }
    }
    assert!(members > 1, "crates/ holds the workspace members");
    Ok(())
}
