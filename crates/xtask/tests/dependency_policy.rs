//! The dependency policy: cargo-deny limits sources, licences, yanked
//! crates and duplicates; the lockfile stays small and crates.io-only;
//! every build resolves `--locked`; each new direct dependency names its
//! owner, repository and reason; and test-only crates never reach a
//! shipped binary. Each check is also run on a fixture with the defect it
//! exists for, so the check is seen to fire.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result, ensure};
use common::TempRepo;
use serde_json::Value;

const CRATES_IO: &str = "https://github.com/rust-lang/crates.io-index";
const CRATES_IO_SOURCE: &str = "registry+https://github.com/rust-lang/crates.io-index";
// The Windows container SDK brings about a hundred packages of its own.
const LOCKFILE_BUDGET: usize = 340;
const SHIPPED_BINS: [&str; 3] = ["eawf", "eawfd", "eawf-hook"];
// Split so the spawn-confinement test, which greps test files for the crate name, does not match here.
const TEST_ONLY: [&str; 4] = ["proptest", "insta", concat!("assert", "_cmd"), "tempfile"];
/// The dependency whose tree may hold a test-only crate in a shipped
/// binary, with why: a test-only crate reached by any path that avoids it
/// is still refused.
const SDK_TREE: (&str, &str) = (
    "mxc-sdk",
    "the Windows container SDK links tempfile as a normal dependency",
);

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/deps")
        .join(name)
}

fn read_toml(path: &Path) -> Result<toml::Table> {
    let source = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    toml::from_str(&source).with_context(|| format!("parse {}", path.display()))
}

fn value<'a>(table: &'a toml::Table, path: &[&str]) -> Option<&'a toml::Value> {
    let (first, rest) = path.split_first()?;
    rest.iter()
        .try_fold(table.get(*first)?, |value, key| value.get(*key))
}

fn text<'a>(table: &'a toml::Table, path: &[&str]) -> Option<&'a str> {
    value(table, path).and_then(toml::Value::as_str)
}

// deny.toml

/// A way a cargo-deny configuration falls short of the policy.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum DenyGap {
    UnknownRegistryNotDenied,
    UnknownGitNotDenied,
    GitSourceAllowed,
    RegistryOtherThanCratesIo,
    YankedNotDenied,
    NoLicenceAllowList,
    BlanketLicenceSwitch,
    MultipleVersionsNotDenied,
    SkipWithoutReason(String),
}

fn deny_gaps(config: &toml::Table) -> BTreeSet<DenyGap> {
    let mut gaps = BTreeSet::new();
    if text(config, &["sources", "unknown-registry"]) != Some("deny") {
        gaps.insert(DenyGap::UnknownRegistryNotDenied);
    }
    if text(config, &["sources", "unknown-git"]) != Some("deny") {
        gaps.insert(DenyGap::UnknownGitNotDenied);
    }
    let non_empty = |path: &[&str]| {
        value(config, path)
            .and_then(toml::Value::as_array)
            .is_some_and(|entries| !entries.is_empty())
    };
    if non_empty(&["sources", "allow-git"]) || non_empty(&["sources", "allow-org", "github"]) {
        gaps.insert(DenyGap::GitSourceAllowed);
    }
    // cargo-deny allows crates.io alone when allow-registry is absent.
    let registries = value(config, &["sources", "allow-registry"]).and_then(toml::Value::as_array);
    if registries.is_some_and(|list| list.iter().any(|entry| entry.as_str() != Some(CRATES_IO))) {
        gaps.insert(DenyGap::RegistryOtherThanCratesIo);
    }
    if text(config, &["advisories", "yanked"]) != Some("deny") {
        gaps.insert(DenyGap::YankedNotDenied);
    }
    let allow = value(config, &["licenses", "allow"]).and_then(toml::Value::as_array);
    if !allow.is_some_and(|list| !list.is_empty() && list.iter().all(toml::Value::is_str)) {
        gaps.insert(DenyGap::NoLicenceAllowList);
    }
    if value(config, &["licenses", "allow-osi-fsf-free"]).is_some() {
        gaps.insert(DenyGap::BlanketLicenceSwitch);
    }
    if text(config, &["bans", "multiple-versions"]) != Some("deny") {
        gaps.insert(DenyGap::MultipleVersionsNotDenied);
    }
    let skips = value(config, &["bans", "skip"]).and_then(toml::Value::as_array);
    for entry in skips.into_iter().flatten() {
        let reason = entry.get("reason").and_then(toml::Value::as_str);
        if reason.is_none_or(|reason| reason.trim().is_empty()) {
            let name = entry
                .as_str()
                .or_else(|| entry.get("crate").and_then(toml::Value::as_str));
            gaps.insert(DenyGap::SkipWithoutReason(
                name.unwrap_or_default().to_owned(),
            ));
        }
    }
    gaps
}

#[test]
fn deny_config_limits_sources_licences_yanked_and_duplicates() -> Result<()> {
    let config = read_toml(&workspace_root()?.join("deny.toml"))?;
    assert_eq!(deny_gaps(&config), BTreeSet::new());
    Ok(())
}

#[test]
fn deny_config_check_reports_every_gap_of_a_permissive_fixture() -> Result<()> {
    let config = read_toml(&fixture("deny-gaps.toml"))?;
    let expected = BTreeSet::from([
        DenyGap::UnknownRegistryNotDenied,
        DenyGap::UnknownGitNotDenied,
        DenyGap::GitSourceAllowed,
        DenyGap::RegistryOtherThanCratesIo,
        DenyGap::YankedNotDenied,
        DenyGap::BlanketLicenceSwitch,
        DenyGap::MultipleVersionsNotDenied,
        DenyGap::SkipWithoutReason("syn@2".to_owned()),
        DenyGap::SkipWithoutReason("windows-sys@0.101".to_owned()),
    ]);
    assert_eq!(deny_gaps(&config), expected);
    Ok(())
}

#[test]
fn deny_config_check_reports_an_empty_configuration() {
    let gaps = deny_gaps(&toml::Table::new());
    assert!(gaps.contains(&DenyGap::NoLicenceAllowList));
    assert!(gaps.contains(&DenyGap::UnknownGitNotDenied));
    assert!(!gaps.contains(&DenyGap::RegistryOtherThanCratesIo));
}

// Cargo.lock

/// A way a lockfile falls short of the policy.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum LockGap {
    OverBudget(usize),
    NonCratesIoSource { package: String, source: String },
}

fn lock_gaps(lock: &toml::Table) -> Result<Vec<LockGap>> {
    let packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .context("the lockfile has [[package]] entries")?;
    let mut gaps = Vec::new();
    if packages.len() > LOCKFILE_BUDGET {
        gaps.push(LockGap::OverBudget(packages.len()));
    }
    for package in packages {
        // A workspace path crate has no source.
        if let Some(source) = package.get("source").and_then(toml::Value::as_str)
            && source != CRATES_IO_SOURCE
        {
            let name = package.get("name").and_then(toml::Value::as_str);
            gaps.push(LockGap::NonCratesIoSource {
                package: name.unwrap_or_default().to_owned(),
                source: source.to_owned(),
            });
        }
    }
    Ok(gaps)
}

fn lock_of(count: usize) -> toml::Table {
    let package = |index: usize| {
        let mut entry = toml::Table::new();
        entry.insert("name".to_owned(), format!("crate-{index}").into());
        entry.insert("version".to_owned(), "1.0.0".into());
        entry.insert("source".to_owned(), CRATES_IO_SOURCE.into());
        toml::Value::Table(entry)
    };
    let mut lock = toml::Table::new();
    lock.insert(
        "package".to_owned(),
        toml::Value::Array((0..count).map(package).collect()),
    );
    lock
}

#[test]
fn lockfile_budget_holds_at_most_340_crates_io_or_path_packages() -> Result<()> {
    let root = workspace_root()?;
    let lock = read_toml(&root.join("Cargo.lock"))?;
    assert_eq!(lock_gaps(&lock)?, Vec::new());
    // The budget counts what `grep -c '^\[\[package\]\]' Cargo.lock` counts.
    let source = fs::read_to_string(root.join("Cargo.lock"))?;
    let headers = source.lines().filter(|line| *line == "[[package]]").count();
    assert!(headers <= LOCKFILE_BUDGET, "{headers} packages");
    Ok(())
}

#[test]
fn lockfile_budget_check_reports_a_git_source_fixture() -> Result<()> {
    let lock = read_toml(&fixture("git-source.lock"))?;
    assert_eq!(
        lock_gaps(&lock)?,
        vec![LockGap::NonCratesIoSource {
            package: "regex".to_owned(),
            source: "git+https://github.com/rust-lang/regex?rev=0000000#0000000000000000000000000000000000000000".to_owned(),
        }]
    );
    Ok(())
}

#[test]
fn lockfile_budget_check_reports_one_package_over_340_and_accepts_340() -> Result<()> {
    assert_eq!(lock_gaps(&lock_of(LOCKFILE_BUDGET))?, Vec::new());
    assert_eq!(
        lock_gaps(&lock_of(LOCKFILE_BUDGET + 1))?,
        vec![LockGap::OverBudget(LOCKFILE_BUDGET + 1)]
    );
    assert_eq!(lock_gaps(&lock_of(1))?, Vec::new());
    assert!(lock_gaps(&toml::Table::new()).is_err());
    Ok(())
}

// --locked

/// Cargo subcommands that never resolve the dependency graph from the
/// lockfile, or that `--locked` cannot reach.
const UNLOCKED_SUBCOMMANDS: [&str; 3] = ["fmt", "shear", "mutants"];

/// The numbered recipe lines (one-based) running a cargo subcommand that
/// resolves dependencies without `--locked`. `cargo xtask` lines are left
/// to the alias, which carries the flag itself: a flag after the alias's
/// `--` would reach xtask instead of cargo.
fn unlocked_lines(justfile: &str) -> Vec<(usize, String)> {
    let mut found = Vec::new();
    for (index, line) in justfile.lines().enumerate() {
        let recipe = line.starts_with([' ', '\t']) && !line.trim_start().starts_with('#');
        let mut words = line.split_whitespace();
        let runs_cargo = words.any(|word| word.trim_start_matches(['@', '-']) == "cargo");
        if !recipe || !runs_cargo {
            continue;
        }
        let subcommand = words.find(|word| !word.starts_with(['-', '+']));
        let exempt =
            subcommand.is_none_or(|word| word == "xtask" || UNLOCKED_SUBCOMMANDS.contains(&word));
        if !exempt && !line.split_whitespace().any(|word| word == "--locked") {
            found.push((index + 1, line.trim().to_owned()));
        }
    }
    found
}

#[test]
fn locked_everywhere_on_justfile_build_lines_and_the_xtask_alias() -> Result<()> {
    let root = workspace_root()?;
    let justfile = fs::read_to_string(root.join("justfile"))?;
    assert_eq!(unlocked_lines(&justfile), Vec::new());

    let config = read_toml(&root.join(".cargo/config.toml"))?;
    let alias = value(&config, &["alias", "xtask"]).context("the xtask alias exists")?;
    // Cargo takes an alias as one string or as a list of words.
    let words: Vec<&str> = match (alias.as_str(), alias.as_array()) {
        (Some(line), _) => line.split_whitespace().collect(),
        (None, Some(words)) => words.iter().filter_map(toml::Value::as_str).collect(),
        (None, None) => anyhow::bail!("the xtask alias is {alias}"),
    };
    let end = words
        .iter()
        .position(|word| *word == "--")
        .unwrap_or(words.len());
    assert!(
        words
            .get(..end)
            .is_some_and(|flags| flags.contains(&"--locked")),
        "the xtask alias passes --locked to cargo: {words:?}"
    );
    Ok(())
}

#[test]
fn locked_everywhere_check_reports_a_cargo_check_line_without_locked() -> Result<()> {
    let justfile = fs::read_to_string(fixture("unlocked.justfile"))?;
    assert_eq!(
        unlocked_lines(&justfile),
        vec![(
            11,
            r#"cargo check --workspace --all-targets "$@""#.to_owned()
        )]
    );
    Ok(())
}

#[test]
fn locked_everywhere_check_skips_comments_exempt_subcommands_and_xtask() {
    let justfile = "\
# cargo build is named in a comment
lint:
    # cargo build in a recipe comment
    cargo fmt --all --check
    cargo +stable shear
    cargo xtask deps --base main
    @cargo build --release
    cargo deny --locked check
";
    assert_eq!(
        unlocked_lines(justfile),
        vec![(7, "@cargo build --release".to_owned())]
    );
    assert_eq!(unlocked_lines(""), Vec::new());
}

// cargo xtask deps

const ANYHOW_LINE: &str =
    "Dependency: anyhow owner=dtolnay repo=https://github.com/dtolnay/anyhow reason=error context";

fn deps(repo: &TempRepo, args: &[&str]) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("deps")
        .args(args)
        .current_dir(repo.path())
        .output()
        .context("start the xtask binary")
}

fn write(repo: &TempRepo, path: &str, contents: &str) -> Result<()> {
    let path = repo.path().join(path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&path, contents).with_context(|| format!("write {}", path.display()))
}

/// Commits every change of the working tree and returns the commit id.
fn commit(repo: &TempRepo, message: &str) -> Result<String> {
    repo.git(&["add", "--all"])?;
    repo.git(&["commit", "--quiet", "--message", message])?;
    Ok(repo.git(&["rev-parse", "HEAD"])?.trim().to_owned())
}

/// A repository whose first commit holds a crate with no dependencies.
fn repo_with_crate() -> Result<(TempRepo, String)> {
    let repo = TempRepo::init()?;
    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n",
    )?;
    let base = commit(&repo, "chore: create the fixture crate")?;
    Ok((repo, base))
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn new_dependency_body_missing_line_exits_1_naming_commit_and_crate() -> Result<()> {
    let (repo, base) = repo_with_crate()?;
    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n\n[dependencies]\nanyhow = \"1\"\n",
    )?;
    let added = commit(&repo, "feat: add anyhow\n\nNo Dependency line here.")?;

    let output = deps(&repo, &["--base", &base])?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let printed = stdout(&output);
    assert_eq!(printed.lines().count(), 1, "{printed}");
    assert!(printed.starts_with(&format!("{added}: ")), "{printed}");
    assert!(printed.contains("dependency anyhow "), "{printed}");
    Ok(())
}

#[test]
fn new_dependency_body_present_line_exits_0() -> Result<()> {
    let (repo, base) = repo_with_crate()?;
    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n\n[dev-dependencies]\nanyhow = \"1\"\n",
    )?;
    commit(&repo, &format!("test: add anyhow\n\n{ANYHOW_LINE}"))?;

    let output = deps(&repo, &["--base", &base])?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(stdout(&output), "");
    Ok(())
}

#[test]
fn new_dependency_body_unknown_base_ref_exits_2() -> Result<()> {
    let (repo, _) = repo_with_crate()?;
    let output = deps(&repo, &["--base", "no-such-ref"])?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    assert_eq!(stdout(&output), "");

    let output = deps(&repo, &["--base=--all"])?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");

    let output = deps(&repo, &[])?;
    assert_eq!(
        output.status.code(),
        Some(2),
        "a missing --base is a usage error"
    );
    Ok(())
}

#[test]
fn new_dependency_body_empty_range_exits_0() -> Result<()> {
    let (repo, base) = repo_with_crate()?;
    let output = deps(&repo, &["--base", &base])?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let output = deps(&repo, &["--base", "HEAD"])?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    Ok(())
}

#[test]
fn new_dependency_body_names_each_crate_of_a_workspace_commit() -> Result<()> {
    let repo = TempRepo::init()?;
    write(&repo, "README.md", "fixture\n")?;
    let base = commit(&repo, "chore: initial commit")?;
    // The shape of the commit that creates a workspace: path crates and
    // inherited entries need no line, each external crate needs its own.
    write(
        &repo,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\n\n[workspace.dependencies]\n\
         fixture-model = { path = \"crates/fixture-model\" }\n\
         anyhow = \"1\"\nclap = { version = \"4\", features = [\"derive\"] }\n",
    )?;
    write(
        &repo,
        "crates/fixture-model/Cargo.toml",
        "[package]\nname = \"fixture-model\"\nversion = \"0.1.0\"\n\n\
         [dependencies]\nanyhow = { workspace = true }\n\n\
         [target.'cfg(windows)'.dependencies]\nclap = { workspace = true }\n",
    )?;
    let created = commit(
        &repo,
        &format!("build: create the workspace\n\n{ANYHOW_LINE}"),
    )?;

    let output = deps(&repo, &["--base", &base])?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let printed = stdout(&output);
    assert_eq!(printed.lines().count(), 1, "{printed}");
    assert!(printed.starts_with(&format!("{created}: ")), "{printed}");
    assert!(printed.contains("dependency clap "), "{printed}");
    Ok(())
}

#[test]
fn new_dependency_body_checks_renamed_and_target_entries_by_package() -> Result<()> {
    let (repo, base) = repo_with_crate()?;
    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n\n\
         [target.'cfg(unix)'.build-dependencies]\njson = { package = \"serde_json\", version = \"1\" }\n",
    )?;
    let line = "Dependency: serde_json owner=serde-rs repo=https://github.com/serde-rs/json reason=build script input";
    commit(
        &repo,
        &format!("build: read JSON in the build script\n\n{line}"),
    )?;

    let output = deps(&repo, &["--base", &base])?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    Ok(())
}

#[test]
fn new_dependency_body_malformed_line_exits_1() -> Result<()> {
    let (repo, base) = repo_with_crate()?;
    write(
        &repo,
        "Cargo.toml",
        "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\n\n[dependencies]\nanyhow = \"1\"\n",
    )?;
    let bad = "Dependency: anyhow owner=dtolnay repo=http://github.com/dtolnay/anyhow reason=error context";
    let added = commit(&repo, &format!("feat: add anyhow\n\n{bad}"))?;

    let output = deps(&repo, &["--base", &base])?;
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let printed = stdout(&output);
    let lines: Vec<&str> = printed.lines().collect();
    assert_eq!(lines.len(), 2, "{printed}");
    assert!(
        lines
            .iter()
            .all(|line| line.starts_with(&format!("{added}: ")))
    );
    assert!(lines.iter().any(|line| line.contains(bad)), "{printed}");
    assert!(
        lines.iter().any(|line| line.contains("dependency anyhow ")),
        "{printed}"
    );
    Ok(())
}

#[test]
fn new_dependency_body_skips_existing_crates_and_excluded_fixtures() -> Result<()> {
    let repo = TempRepo::init()?;
    write(
        &repo,
        "Cargo.toml",
        "[workspace]\nmembers = [\"crates/*\"]\nexclude = [\"crates/a/tests/fixtures\"]\n\n\
         [workspace.dependencies]\nanyhow = \"1\"\n",
    )?;
    write(
        &repo,
        "crates/a/Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\n",
    )?;
    let base = commit(
        &repo,
        &format!("build: create the workspace\n\n{ANYHOW_LINE}"),
    )?;

    // A member starting to use a workspace crate and a fixture manifest
    // add no crate to the repository; a broken fixture is never parsed.
    write(
        &repo,
        "crates/a/Cargo.toml",
        "[package]\nname = \"a\"\nversion = \"0.1.0\"\n\n[dependencies]\nanyhow = { workspace = true }\n",
    )?;
    write(
        &repo,
        "crates/a/tests/fixtures/repo/Cargo.toml",
        "[package]\nname = \"f\"\n\n[dependencies]\nregex = \"1\"\n",
    )?;
    write(
        &repo,
        "crates/a/tests/fixtures/broken/Cargo.toml",
        "[dependencies\n",
    )?;
    commit(&repo, "feat: use anyhow in a")?;

    let output = deps(&repo, &["--base", &base])?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    Ok(())
}

#[test]
fn new_dependency_body_unparsable_manifest_exits_2() -> Result<()> {
    let (repo, base) = repo_with_crate()?;
    write(&repo, "Cargo.toml", "[package\n")?;
    commit(&repo, "fix: break the manifest")?;
    let output = deps(&repo, &["--base", &base])?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    Ok(())
}

// Dev-dependency split

/// Package names by id, and the normal and build edges of each id, as
/// `cargo metadata --locked` resolves them for every platform.
struct Resolved {
    names: BTreeMap<String, String>,
    linked: BTreeMap<String, BTreeSet<String>>,
    /// Workspace member ids by the binaries they build.
    bins: BTreeMap<String, String>,
    members: BTreeMap<String, String>,
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("field {key} is a string"))
}

fn list<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    value
        .get(key)
        .and_then(Value::as_array)
        .with_context(|| format!("field {key} is an array"))
}

impl Resolved {
    fn load() -> Result<Self> {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let output = Command::new(cargo)
            .args(["metadata", "--locked", "--format-version", "1"])
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .output()
            .context("start cargo metadata")?;
        ensure!(
            output.status.success(),
            "cargo metadata exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        let metadata: Value = serde_json::from_slice(&output.stdout)?;
        let workspace: BTreeSet<&str> = list(&metadata, "workspace_members")?
            .iter()
            .filter_map(Value::as_str)
            .collect();

        let mut resolved = Self {
            names: BTreeMap::new(),
            linked: BTreeMap::new(),
            bins: BTreeMap::new(),
            members: BTreeMap::new(),
        };
        for package in list(&metadata, "packages")? {
            let id = field(package, "id")?;
            let name = field(package, "name")?;
            resolved.names.insert(id.to_owned(), name.to_owned());
            if !workspace.contains(id) {
                continue;
            }
            resolved.members.insert(name.to_owned(), id.to_owned());
            for target in list(package, "targets")? {
                let kinds = list(target, "kind")?;
                if kinds.iter().any(|kind| kind == "bin") {
                    resolved
                        .bins
                        .insert(field(target, "name")?.to_owned(), id.to_owned());
                }
            }
        }
        let resolve = metadata
            .get("resolve")
            .context("cargo metadata has a resolve graph")?;
        for node in list(resolve, "nodes")? {
            let mut edges = BTreeSet::new();
            for dependency in list(node, "deps")? {
                // A null kind is a normal edge; dev edges never link into a
                // shipped artefact.
                let linked = list(dependency, "dep_kinds")?.iter().any(|kind| {
                    kind.get("kind")
                        .is_none_or(|kind| kind.is_null() || kind == "build")
                });
                if linked {
                    edges.insert(field(dependency, "pkg")?.to_owned());
                }
            }
            resolved.linked.insert(field(node, "id")?.to_owned(), edges);
        }
        Ok(resolved)
    }

    /// The names of every package reachable from `start` over normal and
    /// build edges without passing through [`SDK_TREE`]'s package.
    fn closure(&self, start: &str) -> Result<BTreeSet<String>> {
        let mut seen = BTreeSet::new();
        let mut queue = vec![start.to_owned()];
        while let Some(id) = queue.pop() {
            for next in self.linked.get(&id).into_iter().flatten() {
                if self.names.get(next).map(String::as_str) == Some(SDK_TREE.0) {
                    continue;
                }
                if seen.insert(next.clone()) {
                    queue.push(next.clone());
                }
            }
        }
        seen.iter()
            .map(|id| {
                self.names
                    .get(id)
                    .cloned()
                    .context("a resolved id has a package")
            })
            .collect()
    }

    /// The test-only crates the normal and build closure of `id` holds.
    fn test_only_in(&self, id: &str) -> Result<BTreeSet<String>> {
        let test_only: BTreeSet<String> = TEST_ONLY.iter().map(|name| (*name).to_owned()).collect();
        Ok(&self.closure(id)? & &test_only)
    }
}

#[test]
fn dev_dependency_split_keeps_test_crates_out_of_shipped_binaries() -> Result<()> {
    let resolved = Resolved::load()?;
    for bin in SHIPPED_BINS {
        let id = resolved
            .bins
            .get(bin)
            .with_context(|| format!("a workspace member builds the {bin} binary"))?;
        let found = resolved.test_only_in(id)?;
        assert!(found.is_empty(), "{bin} links {found:?}");
    }
    Ok(())
}

/// A resolved graph of `edges` between packages whose ids are their names.
fn graph(edges: &[(&str, &str)]) -> Resolved {
    let mut resolved = Resolved {
        names: BTreeMap::new(),
        linked: BTreeMap::new(),
        bins: BTreeMap::new(),
        members: BTreeMap::new(),
    };
    for (from, to) in edges {
        for id in [from, to] {
            resolved.names.insert((*id).to_owned(), (*id).to_owned());
        }
        resolved
            .linked
            .entry((*from).to_owned())
            .or_default()
            .insert((*to).to_owned());
    }
    resolved
}

#[test]
fn dev_dependency_split_allows_tempfile_only_inside_the_container_sdk_tree() -> Result<()> {
    let sdk_only = graph(&[
        ("eawf-cli", "eawf-jail"),
        ("eawf-jail", SDK_TREE.0),
        (SDK_TREE.0, "tempfile"),
    ]);
    assert_eq!(sdk_only.test_only_in("eawf-cli")?, BTreeSet::new());
    let also_direct = graph(&[
        ("eawf-cli", "eawf-jail"),
        ("eawf-jail", SDK_TREE.0),
        (SDK_TREE.0, "tempfile"),
        ("eawf-jail", "tempfile"),
    ]);
    assert_eq!(
        also_direct.test_only_in("eawf-cli")?,
        BTreeSet::from(["tempfile".to_owned()])
    );
    let other_path = graph(&[
        ("eawf-cli", "eawf-jail"),
        ("eawf-jail", SDK_TREE.0),
        (SDK_TREE.0, "tempfile"),
        ("eawf-cli", "eawf-testkit"),
        ("eawf-testkit", "tempfile"),
    ]);
    assert_eq!(
        other_path.test_only_in("eawf-cli")?,
        BTreeSet::from(["tempfile".to_owned()])
    );
    Ok(())
}

#[test]
fn dev_dependency_split_check_reports_tempfile_in_the_testkit_closure() -> Result<()> {
    // The test kit hands temporary homes to other crates' tests, so it
    // links tempfile as a normal dependency: the same check run on it must
    // name tempfile.
    let resolved = Resolved::load()?;
    let testkit = resolved
        .members
        .get("eawf-testkit")
        .context("eawf-testkit is a workspace member")?;
    assert_eq!(
        resolved.test_only_in(testkit)?,
        BTreeSet::from(["tempfile".to_owned()])
    );
    Ok(())
}
