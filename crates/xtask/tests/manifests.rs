//! The member manifests, read as TOML: the crate graph keeps the direction
//! the architecture fixes, every member declares the dependencies planned
//! for it, and every name a cargo-shear ignore list holds is a dependency
//! of that crate that no source able to link it uses. Each check also
//! runs on a fixture with the defect it exists for, most of them manifests
//! of an earlier commit.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use regex::Regex;

const LEAVES: [&str; 3] = ["eawf-model", "eawf-platform", "eawf-layout"];

const MID_TIER: [&str; 5] = [
    "eawf-store",
    "eawf-git",
    "eawf-rules",
    "eawf-jail",
    "eawf-config",
];

/// The crates that may link Tokio.
const TOKIO_LINKERS: [&str; 2] = ["eawf-hub", "eawf-ui"];

/// The crates that reach the hub only over its socket.
const HUB_CLIENTS: [&str; 2] = ["eawf-cli", "eawf-ui"];

/// The platform crates only eawf-platform may name.
const PLATFORM_ONLY: [&str; 2] = ["windows-sys", "libc"];

/// Dependencies a member must not declare with the kinds given: zip at
/// all, and saphyr, which only tests read YAML with, outside the
/// dev-dependencies.
const DROPPED: [(&str, &str, &[Kind]); 2] = [
    ("eawf-release", "zip", &Kind::ALL),
    ("xtask", "saphyr", &Kind::LINKED),
];

/// The windows-sys features eawf-platform enables for named pipes, security
/// descriptors, threads and tokens, and the registry.
const WINDOWS_FEATURES: [&str; 4] = [
    "Win32_Security",
    "Win32_System_Pipes",
    "Win32_System_Registry",
    "Win32_System_Threading",
];

/// The planned dependencies of each member: normal, then dev.
const PLANNED: [(&str, &[&str], &[&str]); 16] = [
    ("eawf-layout", &[], &[]),
    (
        "eawf-model",
        &[
            "serde",
            "serde_json",
            "schemars",
            "thiserror",
            "serde-saphyr",
            "sha2",
        ],
        &["proptest", "insta"],
    ),
    ("eawf-platform", &["thiserror", "windows-sys", "libc"], &[]),
    (
        "eawf-config",
        &[
            "eawf-model",
            "serde",
            "toml",
            "toml_edit",
            "schemars",
            "thiserror",
        ],
        &["insta"],
    ),
    (
        "eawf-store",
        &[
            "eawf-model",
            "eawf-layout",
            "eawf-platform",
            "eawf-config",
            "serde",
            "serde-saphyr",
            "serde_json",
            "sha2",
            "thiserror",
        ],
        &["tempfile", "proptest", "flate2", "tar"],
    ),
    ("eawf-git", &["eawf-model", "eawf-layout", "thiserror"], &[]),
    (
        "eawf-rules",
        &["eawf-model", "eawf-layout", "thiserror"],
        &[],
    ),
    (
        "eawf-jail",
        &["eawf-model", "eawf-platform", "thiserror"],
        &[],
    ),
    (
        "eawf-hub",
        &[
            "eawf-model",
            "eawf-layout",
            "eawf-config",
            "eawf-store",
            "eawf-platform",
            "eawf-git",
            "tokio",
            "tracing",
            "tracing-subscriber",
            "serde",
            "serde_json",
            "thiserror",
            "anyhow",
        ],
        &["eawf-testkit", "tempfile"],
    ),
    (
        "eawf-release",
        &[
            "eawf-store",
            "eawf-git",
            "eawf-model",
            "serde",
            "serde_json",
            "semver",
            "sha2",
            "base64",
            "toml",
            "flate2",
            "tar",
            "thiserror",
        ],
        &["tempfile"],
    ),
    ("eawf-reflect", &[], &[]),
    (
        "eawf-cli",
        &[
            "eawf-model",
            "eawf-layout",
            "eawf-config",
            "eawf-store",
            "eawf-platform",
            "clap",
            "clap_complete",
            "serde",
            "serde_json",
            "anyhow",
        ],
        &["insta", "tempfile", "eawf-testkit"],
    ),
    ("eawf-ui", &["ratatui", "crossterm"], &[]),
    ("eawf-hook", &["eawf-layout", "serde_json"], &[]),
    (
        "eawf-testkit",
        &[
            "tempfile",
            "serde_json",
            "eawf-layout",
            "eawf-model",
            "eawf-store",
        ],
        &["eawf-hub"],
    ),
    (
        "xtask",
        &[
            "anyhow",
            "clap",
            "serde",
            "serde_json",
            "toml",
            "regex",
            "sha2",
        ],
        &["tempfile", "saphyr"],
    ),
];

/// Each member whose cargo-shear ignore list is not empty, with every name
/// the list holds and why cargo-shear flags that dependency without it.
const SHEAR_IGNORED: [(&str, &[(&str, &str)]); 11] = [
    (
        "eawf-cli",
        &[
            ("anyhow", "planned; no code uses it yet"),
            (
                "clap_complete",
                "planned shell completions; no code uses it yet",
            ),
            ("insta", "planned snapshot tests; no test uses it yet"),
        ],
    ),
    (
        "eawf-config",
        &[("insta", "planned snapshot tests; no test uses it yet")],
    ),
    (
        "eawf-git",
        &[("eawf-model", "planned; no code uses it yet")],
    ),
    (
        "eawf-hub",
        &[(
            "anyhow",
            "planned for the daemon; only tests use it, so cargo-shear calls it misplaced",
        )],
    ),
    (
        "eawf-jail",
        &[
            ("eawf-model", "the jail policy compiler has no code yet"),
            ("eawf-platform", "the jail policy compiler has no code yet"),
            ("thiserror", "the jail policy compiler has no code yet"),
        ],
    ),
    (
        "eawf-model",
        &[("insta", "planned snapshot tests; no test uses it yet")],
    ),
    (
        "eawf-release",
        &[
            ("base64", "planned; no code uses it yet"),
            ("eawf-git", "planned; no code uses it yet"),
            ("eawf-model", "planned; no code uses it yet"),
            ("flate2", "planned; no code uses it yet"),
        ],
    ),
    (
        "eawf-rules",
        &[
            ("eawf-layout", "the rule renderer has no code yet"),
            ("eawf-model", "the rule renderer has no code yet"),
            ("thiserror", "the rule renderer has no code yet"),
        ],
    ),
    (
        "eawf-store",
        &[
            ("eawf-platform", "planned; no code uses it yet"),
            ("serde-saphyr", "planned; no code uses it yet"),
        ],
    ),
    (
        "eawf-testkit",
        &[("eawf-hub", "planned dev-dependency; no test uses it yet")],
    ),
    (
        "eawf-ui",
        &[
            ("crossterm", "the console has no code yet"),
            ("ratatui", "the console has no code yet"),
        ],
    ),
];

/// A dependency table of a manifest, at its top level or under a
/// `[target.<cfg>]` table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Normal,
    Dev,
    Build,
}

impl Kind {
    const ALL: [Self; 3] = [Self::Normal, Self::Dev, Self::Build];

    /// The kinds whose crates end up in the crate's own artefact.
    const LINKED: [Self; 2] = [Self::Normal, Self::Build];

    fn table(self) -> &'static str {
        match self {
            Self::Normal => "dependencies",
            Self::Dev => "dev-dependencies",
            Self::Build => "build-dependencies",
        }
    }

    /// The paths under a member folder whose sources Cargo builds with the
    /// dependencies of this kind in scope.
    fn source_roots(self) -> &'static [&'static str] {
        match self {
            Self::Normal => &["src"],
            Self::Dev => &["src", "tests", "benches", "examples"],
            Self::Build => &["build.rs"],
        }
    }
}

/// One member manifest: its crate name and its parsed text.
struct Manifest {
    name: String,
    table: toml::Table,
}

impl Manifest {
    /// Parses `text` as the manifest of crate `name`.
    ///
    /// # Errors
    ///
    /// Fails when `text` is not TOML.
    fn parse(name: &str, text: &str) -> Result<Self> {
        Ok(Self {
            name: name.to_owned(),
            table: text
                .parse()
                .with_context(|| format!("parse the Cargo.toml of {name}"))?,
        })
    }

    /// The tables of `kind` at the top level and under every target.
    fn tables(&self, kind: Kind) -> Vec<(Option<&str>, &toml::Table)> {
        let mut found: Vec<(Option<&str>, &toml::Table)> = self
            .table
            .get(kind.table())
            .and_then(toml::Value::as_table)
            .map(|table| (None, table))
            .into_iter()
            .collect();
        for (cfg, target) in self
            .table
            .get("target")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
        {
            if let Some(table) = target.get(kind.table()).and_then(toml::Value::as_table) {
                found.push((Some(cfg.as_str()), table));
            }
        }
        found
    }

    /// The names of the dependencies declared with one of `kinds`, for any
    /// target.
    fn declared(&self, kinds: &[Kind]) -> BTreeSet<String> {
        kinds
            .iter()
            .flat_map(|kind| self.tables(*kind))
            .flat_map(|(_, table)| table.keys().cloned())
            .collect()
    }

    /// The names of `[package.metadata.cargo-shear] ignored`; empty without
    /// the list.
    ///
    /// # Errors
    ///
    /// Fails when the list is not an array of strings.
    fn shear_ignored(&self) -> Result<Vec<String>> {
        let Some(ignored) = self
            .table
            .get("package")
            .and_then(|package| package.get("metadata"))
            .and_then(|metadata| metadata.get("cargo-shear"))
            .and_then(|shear| shear.get("ignored"))
        else {
            return Ok(Vec::new());
        };
        ignored
            .as_array()
            .with_context(|| format!("{}: cargo-shear ignored is not an array", self.name))?
            .iter()
            .map(|name| {
                name.as_str().map(str::to_owned).with_context(|| {
                    format!("{}: cargo-shear ignores a non-string {name}", self.name)
                })
            })
            .collect()
    }
}

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/manifests")
        .join(name)
}

fn read(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("read {}", path.display()))
}

/// The root manifest and every member manifest under `crates/`, by name.
fn committed() -> Result<(toml::Table, Vec<Manifest>)> {
    let root = workspace_root()?;
    let workspace: toml::Table = read(&root.join("Cargo.toml"))?
        .parse()
        .context("parse the root Cargo.toml")?;
    let mut members = Vec::new();
    for entry in fs::read_dir(root.join("crates"))? {
        let dir = entry?.path();
        let path = dir.join("Cargo.toml");
        if path.is_file() {
            let name = dir
                .file_name()
                .context("a member folder has a name")?
                .to_string_lossy()
                .into_owned();
            members.push(Manifest::parse(&name, &read(&path)?)?);
        }
    }
    members.sort_by(|a, b| a.name.cmp(&b.name));
    ensure!(!members.is_empty(), "no member manifest under crates/");
    Ok((workspace, members))
}

/// `members` with the manifest named like `replacement` swapped for it.
fn with(mut members: Vec<Manifest>, replacement: Manifest) -> Vec<Manifest> {
    members.retain(|member| member.name != replacement.name);
    members.push(replacement);
    members
}

fn set<'a>(names: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    names.into_iter().map(str::to_owned).collect()
}

/// The members `start` reaches through `edges`, `start` left out.
fn reachable(edges: &BTreeMap<String, BTreeSet<String>>, start: &str) -> BTreeSet<String> {
    let mut seen = BTreeSet::new();
    let mut queue = vec![start.to_owned()];
    while let Some(name) = queue.pop() {
        for next in edges.get(&name).into_iter().flatten() {
            if seen.insert(next.clone()) {
                queue.push(next.clone());
            }
        }
    }
    seen
}

/// The ways `workspace` and `members` break the crate graph rules: the hook
/// links only eawf-layout and serde_json, only the hub and the console link
/// Tokio, neither the command line nor the console reaches the hub, only
/// eawf-platform names the platform crates, leaves and the middle tier
/// point only down, eawf-testkit takes the hub as a dev-dependency only,
/// the linked edges form no cycle, and the dropped dependencies stay
/// dropped. Empty when every rule holds.
fn graph_violations(workspace: &toml::Table, members: &[Manifest]) -> Vec<String> {
    let names: BTreeSet<String> = members.iter().map(|member| member.name.clone()).collect();
    let mut violations = Vec::new();
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for member in members {
        let name = member.name.as_str();
        let linked = member.declared(&Kind::LINKED);
        let every = member.declared(&Kind::ALL);
        let inner = &linked & &names;

        if name == "eawf-hook" {
            let allowed = set(["eawf-layout", "serde_json"]);
            let outside: Vec<_> = linked.difference(&allowed).collect();
            if !outside.is_empty() {
                violations.push(format!("eawf-hook links {outside:?}"));
            }
        }
        if linked.contains("tokio") && !TOKIO_LINKERS.contains(&name) {
            violations.push(format!("{name} links tokio"));
        }
        for platform in PLATFORM_ONLY {
            if every.contains(platform) && name != "eawf-platform" {
                violations.push(format!("{name} names {platform}"));
            }
        }
        for (owner, dropped, kinds) in DROPPED {
            if name == owner && member.declared(kinds).contains(dropped) {
                violations.push(format!("{name} declares {dropped}"));
            }
        }
        if LEAVES.contains(&name) && !inner.is_empty() {
            violations.push(format!("leaf {name} depends on {inner:?}"));
        }
        if MID_TIER.contains(&name) {
            let mut allowed = set(LEAVES);
            // The store reads the merged configuration layers it persists.
            if name == "eawf-store" {
                allowed.insert("eawf-config".to_owned());
            }
            let outside: Vec<_> = inner.difference(&allowed).collect();
            if !outside.is_empty() {
                violations.push(format!("{name} depends on {outside:?}"));
            }
        }
        if name == "eawf-testkit" && linked.contains("eawf-hub") {
            violations.push("eawf-testkit links eawf-hub".to_owned());
        }
        edges.insert(member.name.clone(), inner);
    }

    for client in HUB_CLIENTS {
        if reachable(&edges, client).contains("eawf-hub") {
            violations.push(format!("{client} reaches eawf-hub"));
        }
    }

    // Kahn's algorithm over the linked edges: a member left over sits on a
    // cycle or depends on one. Dev edges stay out, as Cargo builds a
    // dev-only cycle.
    let mut remaining = edges;
    loop {
        let ready: Vec<String> = remaining
            .iter()
            .filter(|(_, deps)| deps.iter().all(|dep| !remaining.contains_key(dep)))
            .map(|(name, _)| name.clone())
            .collect();
        if ready.is_empty() {
            break;
        }
        for name in ready {
            remaining.remove(&name);
        }
    }
    if !remaining.is_empty() {
        violations.push(format!(
            "members on or above a linked cycle: {:?}",
            remaining.keys().collect::<Vec<_>>()
        ));
    }

    let workspace_zip = workspace
        .get("workspace")
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(|dependencies| dependencies.get("zip"))
        .is_some();
    if workspace_zip {
        violations.push("[workspace.dependencies] lists zip".to_owned());
    }
    violations
}

/// The planned dependencies `members` lack, each member of [`PLANNED`]
/// that has no manifest, and the platform crates eawf-platform does not
/// declare for their target with the planned windows-sys features. Empty
/// when every plan holds.
fn planned_violations(members: &[Manifest]) -> Vec<String> {
    let mut violations = Vec::new();
    for (name, normal, dev) in PLANNED {
        let Some(member) = members.iter().find(|member| member.name == name) else {
            violations.push(format!("{name} has no manifest"));
            continue;
        };
        for (kind, planned) in [(Kind::Normal, normal), (Kind::Dev, dev)] {
            let missing: Vec<_> = set(planned.iter().copied())
                .difference(&member.declared(&[kind]))
                .cloned()
                .collect();
            if !missing.is_empty() {
                violations.push(format!("{name} lacks {} {missing:?}", kind.table()));
            }
        }
        if name != "eawf-platform" {
            continue;
        }
        let tables = member.tables(Kind::Normal);
        let under = |cfg: &str, crate_name: &str| {
            tables
                .iter()
                .find(|(target, _)| *target == Some(cfg))
                .and_then(|(_, table)| table.get(crate_name))
        };
        if under("cfg(unix)", "libc").is_none() {
            violations.push("eawf-platform does not declare libc for cfg(unix)".to_owned());
        }
        let features: BTreeSet<String> = under("cfg(windows)", "windows-sys")
            .and_then(|spec| spec.get("features"))
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(toml::Value::as_str)
            .map(str::to_owned)
            .collect();
        let missing: Vec<_> = set(WINDOWS_FEATURES)
            .difference(&features)
            .cloned()
            .collect();
        if !missing.is_empty() {
            violations.push(format!(
                "eawf-platform enables no windows-sys features {missing:?} for cfg(windows)"
            ));
        }
    }
    violations
}

/// Each name a cargo-shear ignore list of `members` holds that its crate
/// does not declare; empty when every ignored name is a dependency.
///
/// # Errors
///
/// Fails when an ignore list is not an array of strings.
fn ignore_violations(members: &[Manifest]) -> Result<Vec<String>> {
    let mut violations = Vec::new();
    for member in members {
        let declared = member.declared(&Kind::ALL);
        for name in member.shear_ignored()? {
            if !declared.contains(&name) {
                violations.push(format!(
                    "{}: cargo-shear ignores {name}, which it does not declare",
                    member.name
                ));
            }
        }
    }
    Ok(violations)
}

/// Adds every `.rs` file at or below `path` to `found`; a missing path adds
/// nothing. Folders named `fixtures` stay out, as Cargo builds none of
/// their files.
///
/// # Errors
///
/// Fails when a folder cannot be listed.
fn rust_files(path: &Path, found: &mut BTreeSet<PathBuf>) -> Result<()> {
    if path.is_file() {
        if path.extension().is_some_and(|extension| extension == "rs") {
            found.insert(path.to_owned());
        }
        return Ok(());
    }
    if !path.is_dir() || path.file_name().is_some_and(|name| name == "fixtures") {
        return Ok(());
    }
    for entry in fs::read_dir(path).with_context(|| format!("list {}", path.display()))? {
        rust_files(&entry?.path(), found)?;
    }
    Ok(())
}

/// Each name the cargo-shear ignore list of `member` holds that a source
/// in scope for one of its dependency kinds uses, `dir` being the member's
/// folder; empty when the list names only unused dependencies. A source
/// uses a crate when a line that is not a `//` comment names `crate::` or
/// `use crate` or `extern crate crate`. A normal dependency only tests use
/// passes, as cargo-shear flags it as misplaced unless ignored.
///
/// # Errors
///
/// Fails when the ignore list is malformed or a source cannot be read.
fn use_violations(member: &Manifest, dir: &Path) -> Result<Vec<String>> {
    let mut violations = Vec::new();
    for name in member.shear_ignored()? {
        let ident = regex::escape(&name.replace('-', "_"));
        let pattern = Regex::new(&format!(
            r"\b{ident}::|\b(?:use|extern\s+crate)\s+{ident}\b"
        ))?;
        let mut files = BTreeSet::new();
        for kind in Kind::ALL {
            if member.declared(&[kind]).contains(&name) {
                for root in kind.source_roots() {
                    rust_files(&dir.join(root), &mut files)?;
                }
            }
        }
        for file in files {
            let used = read(&file)?
                .lines()
                .filter(|line| !line.trim_start().starts_with("//"))
                .any(|line| pattern.is_match(line));
            if used {
                let relative = file.strip_prefix(dir)?;
                violations.push(format!(
                    "{}: cargo-shear ignores {name}, which {} uses",
                    member.name,
                    relative.to_string_lossy().replace('\\', "/")
                ));
                break;
            }
        }
    }
    Ok(violations)
}

#[test]
fn manifest_graph_keeps_the_spec_direction_in_the_committed_manifests() -> Result<()> {
    let (workspace, members) = committed()?;
    assert_eq!(members.len(), PLANNED.len());
    assert_eq!(graph_violations(&workspace, &members), Vec::<String>::new());
    Ok(())
}

#[test]
fn manifest_graph_refuses_the_zip_dependency_of_an_earlier_commit() -> Result<()> {
    let (_, members) = committed()?;
    let release = Manifest::parse("eawf-release", &read(&fixture("release-zip.toml"))?)?;
    let workspace: toml::Table = read(&fixture("workspace-zip.toml"))?.parse()?;
    assert_eq!(
        graph_violations(&workspace, &with(members, release)),
        vec![
            "eawf-release declares zip".to_owned(),
            "[workspace.dependencies] lists zip".to_owned(),
        ]
    );
    Ok(())
}

#[test]
fn manifest_graph_refuses_tokio_platform_crates_and_dropped_crates_outside_their_owners()
-> Result<()> {
    let (workspace, members) = committed()?;
    let hook = Manifest::parse(
        "eawf-hook",
        "[dependencies]\neawf-layout = {}\nserde_json = {}\ntokio = {}\n\
         [target.'cfg(unix)'.dev-dependencies]\nlibc = {}\n",
    )?;
    let xtask = Manifest::parse("xtask", "[build-dependencies]\nsaphyr = {}\n")?;
    let members = with(with(members, hook), xtask);
    assert_eq!(
        graph_violations(&workspace, &members),
        vec![
            "eawf-hook links [\"tokio\"]".to_owned(),
            "eawf-hook links tokio".to_owned(),
            "eawf-hook names libc".to_owned(),
            "xtask declares saphyr".to_owned(),
        ]
    );
    Ok(())
}

#[test]
fn manifest_graph_refuses_a_client_reaching_the_hub_and_a_linked_cycle() -> Result<()> {
    let (workspace, members) = committed()?;
    // The command line reaches the hub through the store, and the store and
    // the configuration then depend on each other.
    let store = Manifest::parse(
        "eawf-store",
        "[dependencies]\neawf-config = {}\neawf-hub = {}\n",
    )?;
    let config = Manifest::parse("eawf-config", "[build-dependencies]\neawf-store = {}\n")?;
    let testkit = Manifest::parse("eawf-testkit", "[dependencies]\neawf-hub = {}\n")?;
    let members = with(with(with(members, store), config), testkit);
    let violations = graph_violations(&workspace, &members);
    assert_eq!(violations.len(), 5, "{violations:?}");
    assert_eq!(
        violations[..4],
        [
            "eawf-store depends on [\"eawf-hub\"]".to_owned(),
            "eawf-config depends on [\"eawf-store\"]".to_owned(),
            "eawf-testkit links eawf-hub".to_owned(),
            "eawf-cli reaches eawf-hub".to_owned(),
        ],
    );
    // Every member above the cycle stays left over with it.
    assert!(
        violations[4].starts_with("members on or above a linked cycle: [")
            && violations[4].contains("\"eawf-config\"")
            && violations[4].contains("\"eawf-store\""),
        "{violations:?}"
    );
    Ok(())
}

#[test]
fn manifest_graph_accepts_a_dev_only_cycle_and_a_leaf_without_dependencies() -> Result<()> {
    let empty = toml::Table::new();
    let members = [
        Manifest::parse("eawf-hub", "[dev-dependencies]\neawf-testkit = {}\n")?,
        Manifest::parse("eawf-testkit", "[dev-dependencies]\neawf-hub = {}\n")?,
        Manifest::parse("eawf-layout", "")?,
        Manifest::parse("xtask", "[dev-dependencies]\nsaphyr = {}\n")?,
    ];
    assert_eq!(graph_violations(&empty, &members), Vec::<String>::new());
    assert_eq!(graph_violations(&empty, &[]), Vec::<String>::new());
    Ok(())
}

#[test]
fn manifest_shear_ignores_declared_hold_with_the_planned_lists() -> Result<()> {
    let (_, members) = committed()?;
    assert_eq!(planned_violations(&members), Vec::<String>::new());
    assert_eq!(ignore_violations(&members)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn manifest_shear_ignores_declared_refuses_an_ignore_left_after_its_dependency() -> Result<()> {
    let xtask = Manifest::parse("xtask", &read(&fixture("xtask-undeclared-ignore.toml"))?)?;
    assert_eq!(
        ignore_violations(&[xtask])?,
        vec!["xtask: cargo-shear ignores saphyr, which it does not declare".to_owned()]
    );
    let declared_by_target = Manifest::parse(
        "eawf-platform",
        "[package.metadata.cargo-shear]\nignored = [\"libc\"]\n\
         [target.'cfg(unix)'.dependencies]\nlibc = {}\n",
    )?;
    assert_eq!(
        ignore_violations(&[declared_by_target])?,
        Vec::<String>::new()
    );
    Ok(())
}

#[test]
fn manifest_shear_ignores_declared_refuses_a_malformed_ignore_list() -> Result<()> {
    for list in ["\"tokio\"", "[1]"] {
        let manifest = Manifest::parse(
            "eawf-hub",
            &format!("[package.metadata.cargo-shear]\nignored = {list}\n"),
        )?;
        assert!(ignore_violations(&[manifest]).is_err(), "{list} passed");
    }
    assert!(Manifest::parse("eawf-hub", "[package\n").is_err());
    Ok(())
}

#[test]
fn manifest_shear_ignores_declared_refuses_a_missing_plan() -> Result<()> {
    let (_, members) = committed()?;
    let platform = Manifest::parse(
        "eawf-platform",
        "[dependencies]\nthiserror = {}\nlibc = {}\n\
         [target.'cfg(windows)'.dependencies]\n\
         windows-sys = { features = [\"Win32_Security\", \"Win32_System_Pipes\"] }\n",
    )?;
    let mut members = with(members, platform);
    members.retain(|member| member.name != "eawf-reflect");
    let hub = Manifest::parse("eawf-hub", "[dependencies]\ntokio = {}\n")?;
    let members = with(members, hub);
    let violations = planned_violations(&members);
    assert_eq!(violations.len(), 5, "{violations:?}");
    assert_eq!(
        violations[0],
        "eawf-platform does not declare libc for cfg(unix)"
    );
    assert_eq!(
        violations[1],
        "eawf-platform enables no windows-sys features \
         [\"Win32_System_Registry\", \"Win32_System_Threading\"] for cfg(windows)"
    );
    assert!(
        violations[2].starts_with("eawf-hub lacks dependencies [\"anyhow\""),
        "{violations:?}"
    );
    assert_eq!(
        violations[3],
        "eawf-hub lacks dev-dependencies [\"eawf-testkit\", \"tempfile\"]"
    );
    assert_eq!(violations[4], "eawf-reflect has no manifest");
    Ok(())
}

#[test]
fn manifest_shear_ignores_unused_hold_in_the_committed_manifests() -> Result<()> {
    let root = workspace_root()?;
    let (_, members) = committed()?;
    let mut lists = BTreeMap::new();
    for member in &members {
        let dir = root.join("crates").join(&member.name);
        assert_eq!(use_violations(member, &dir)?, Vec::<String>::new());
        let ignored = member.shear_ignored()?;
        if !ignored.is_empty() {
            lists.insert(member.name.as_str(), ignored);
        }
    }
    let pinned: BTreeMap<&str, Vec<String>> = SHEAR_IGNORED
        .iter()
        .map(|(name, entries)| {
            (
                *name,
                entries.iter().map(|(dep, _)| (*dep).to_owned()).collect(),
            )
        })
        .collect();
    assert_eq!(lists, pinned);
    assert!(
        SHEAR_IGNORED
            .iter()
            .flat_map(|(_, entries)| entries.iter())
            .all(|(_, why)| !why.is_empty())
    );
    Ok(())
}

#[test]
fn manifest_shear_ignores_unused_refuses_the_used_ignores_of_an_earlier_commit() -> Result<()> {
    // The command line's manifest from before its ignore list was pruned,
    // read against the committed command line sources.
    let cli = Manifest::parse("eawf-cli", &read(&fixture("cli-used-ignore.toml"))?)?;
    let violations = use_violations(&cli, &workspace_root()?.join("crates/eawf-cli"))?;
    let used = [
        "eawf-config",
        "eawf-layout",
        "eawf-model",
        "eawf-platform",
        "eawf-store",
        "eawf-testkit",
        "serde",
        "serde_json",
        "tempfile",
    ];
    assert_eq!(violations.len(), used.len(), "{violations:?}");
    for (violation, name) in violations.iter().zip(used) {
        assert!(
            violation.starts_with(&format!("eawf-cli: cargo-shear ignores {name}, which ")),
            "{violations:?}"
        );
    }
    Ok(())
}

#[test]
fn manifest_shear_ignores_unused_reads_the_sources_in_scope_for_each_kind() -> Result<()> {
    let dir = tempfile::tempdir()?;
    fs::create_dir_all(dir.path().join("src"))?;
    fs::create_dir_all(dir.path().join("tests/fixtures"))?;
    fs::write(
        dir.path().join("src/lib.rs"),
        "//! Mentions tokio::spawn in a comment only.\nuse serde_json as json;\n",
    )?;
    fs::write(
        dir.path().join("tests/flow.rs"),
        "fn flow() -> anyhow::Result<()> { insta::assert_snapshot!(\"\"); Ok(()) }\n",
    )?;
    fs::write(dir.path().join("tests/fixtures/lib.rs"), "use tempfile;\n")?;
    let hub = Manifest::parse(
        "eawf-hub",
        "[package.metadata.cargo-shear]\n\
         ignored = [\"anyhow\", \"insta\", \"serde_json\", \"tempfile\", \"tokio\"]\n\
         [dependencies]\nanyhow = {}\nserde_json = {}\ntokio = {}\n\
         [dev-dependencies]\ninsta = {}\ntempfile = {}\n",
    )?;
    assert_eq!(
        use_violations(&hub, dir.path())?,
        vec![
            "eawf-hub: cargo-shear ignores insta, which tests/flow.rs uses".to_owned(),
            "eawf-hub: cargo-shear ignores serde_json, which src/lib.rs uses".to_owned(),
        ]
    );
    let unlisted = Manifest::parse("eawf-hub", "[dependencies]\ntokio = {}\n")?;
    assert_eq!(use_violations(&unlisted, dir.path())?, Vec::<String>::new());
    Ok(())
}
