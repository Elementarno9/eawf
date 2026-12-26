//! The workspace shape every later change builds on: the member set, the
//! crate graph, where each planned dependency sits, and the xtask verbs.
//! The graph is read from `cargo metadata`, so the checks see what Cargo
//! resolves rather than what a manifest seems to say.

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

const MEMBERS: [&str; 18] = [
    "eawf-model",
    "eawf-layout",
    "eawf-config",
    "eawf-store",
    "eawf-git",
    "eawf-rules",
    "eawf-jail",
    "eawf-jail-relay",
    "eawf-jail-probe",
    "eawf-platform",
    "eawf-hub",
    "eawf-release",
    "eawf-reflect",
    "eawf-cli",
    "eawf-ui",
    "eawf-hook",
    "eawf-testkit",
    "xtask",
];

const LEAVES: [&str; 3] = ["eawf-model", "eawf-platform", "eawf-layout"];

const MID_TIER: [&str; 5] = [
    "eawf-store",
    "eawf-git",
    "eawf-rules",
    "eawf-jail",
    "eawf-config",
];

/// The external crates the standards confine to named members.
const PLACEMENT: [(&str, &[&str]); 9] = [
    ("windows-sys", &["eawf-platform"]),
    ("rusqlite", &["eawf-hub"]),
    ("mxc-sdk", &["eawf-jail"]),
    ("clap", &["eawf-cli", "xtask"]),
    ("clap_complete", &["eawf-cli", "xtask"]),
    ("ratatui", &["eawf-ui"]),
    ("crossterm", &["eawf-ui"]),
    ("serde-saphyr", &["eawf-model", "eawf-store"]),
    ("serde_yaml", &[]),
];

/// The planned dependencies of each member: normal, then dev.
const PLANNED: [(&str, &[&str], &[&str]); 18] = [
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
    ("eawf-platform", &["thiserror", "windows-sys"], &[]),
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
            "serde_json",
            "sha2",
            "thiserror",
        ],
        &["tempfile", "proptest"],
    ),
    (
        "eawf-git",
        &["eawf-model", "eawf-layout", "thiserror"],
        &["tempfile"],
    ),
    (
        "eawf-rules",
        &["eawf-model", "eawf-layout", "thiserror"],
        &[],
    ),
    (
        "eawf-jail",
        &[
            "eawf-hook",
            "eawf-model",
            "eawf-platform",
            "eawf-layout",
            "serde",
            "serde_json",
            "sha2",
            "thiserror",
        ],
        &[],
    ),
    ("eawf-jail-relay", &[], &[]),
    ("eawf-jail-probe", &["eawf-model", "serde_json"], &[]),
    (
        "eawf-hub",
        &[
            "eawf-jail",
            "rusqlite",
            "tokio",
            "tracing",
            "tracing-subscriber",
            "serde",
            "serde_json",
            "thiserror",
        ],
        &["anyhow", "eawf-jail", "tokio"],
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
        &["clap", "clap_complete", "serde_json", "anyhow", "eawf-jail"],
        &["insta"],
    ),
    ("eawf-ui", &["ratatui", "crossterm"], &[]),
    ("eawf-hook", &["eawf-layout", "serde_json"], &[]),
    ("eawf-testkit", &["tempfile"], &["eawf-hub"]),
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

/// Each xtask verb and its module under `crates/xtask/src/`.
const VERBS: [(&str, &str); 9] = [
    ("affected", "affected.rs"),
    ("quarantine", "quarantine.rs"),
    ("scan", "scan/mod.rs"),
    ("deps", "deps.rs"),
    ("ledger", "ledger.rs"),
    ("perf", "perf/mod.rs"),
    ("size", "size.rs"),
    ("buildenv", "buildenv.rs"),
    ("release-facts", "release_facts.rs"),
];

/// The kind of a declared dependency, as `cargo metadata` names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Normal,
    Dev,
    Build,
}

impl Kind {
    fn of(dependency: &Value) -> Result<Self> {
        match dependency.get("kind").and_then(Value::as_str) {
            None => Ok(Self::Normal),
            Some("dev") => Ok(Self::Dev),
            Some("build") => Ok(Self::Build),
            Some(other) => anyhow::bail!("unknown dependency kind {other}"),
        }
    }
}

/// The workspace as `cargo metadata --locked` resolves it.
struct Graph {
    root: PathBuf,
    /// Package objects of the workspace members, by name.
    members: BTreeMap<String, Value>,
    /// Package names by package id, for every package of the lockfile.
    names: BTreeMap<String, String>,
    /// Resolved normal dependencies by package id, on the host platform.
    normal: BTreeMap<String, BTreeSet<String>>,
}

impl Graph {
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

        let mut names = BTreeMap::new();
        let mut packages = BTreeMap::new();
        for package in array(&metadata, "packages")? {
            let id = text(package, "id")?.to_owned();
            names.insert(id.clone(), text(package, "name")?.to_owned());
            packages.insert(id, package.clone());
        }
        let mut members = BTreeMap::new();
        for id in array(&metadata, "workspace_members")? {
            let id = id.as_str().context("a workspace member id is a string")?;
            let package = packages
                .remove(id)
                .context("a workspace member has a package")?;
            members.insert(text(&package, "name")?.to_owned(), package);
        }
        let mut normal = BTreeMap::new();
        let resolve = metadata
            .get("resolve")
            .context("cargo metadata has a resolve graph")?;
        for node in array(resolve, "nodes")? {
            let mut edges = BTreeSet::new();
            for dependency in array(node, "deps")? {
                let is_normal = array(dependency, "dep_kinds")?
                    .iter()
                    .any(|kind| kind.get("kind").is_none_or(Value::is_null));
                if is_normal {
                    edges.insert(text(dependency, "pkg")?.to_owned());
                }
            }
            normal.insert(text(node, "id")?.to_owned(), edges);
        }
        Ok(Self {
            root: PathBuf::from(text(&metadata, "workspace_root")?),
            members,
            names,
            normal,
        })
    }

    fn member(&self, name: &str) -> Result<&Value> {
        self.members
            .get(name)
            .with_context(|| format!("{name} is a workspace member"))
    }

    /// The declared dependencies of `member` with one of `kinds`.
    fn declared(&self, member: &str, kinds: &[Kind]) -> Result<Vec<&Value>> {
        let mut found = Vec::new();
        for dependency in array(self.member(member)?, "dependencies")? {
            if kinds.contains(&Kind::of(dependency)?) {
                found.push(dependency);
            }
        }
        Ok(found)
    }

    fn declared_names(&self, member: &str, kinds: &[Kind]) -> Result<BTreeSet<String>> {
        self.declared(member, kinds)?
            .into_iter()
            .map(|dependency| Ok(text(dependency, "name")?.to_owned()))
            .collect()
    }

    /// The names of every package `member` links through normal edges.
    fn normal_closure(&self, member: &str) -> Result<BTreeSet<String>> {
        let start = text(self.member(member)?, "id")?;
        let mut seen = BTreeSet::new();
        let mut queue = vec![start.to_owned()];
        while let Some(id) = queue.pop() {
            for next in self.normal.get(&id).into_iter().flatten() {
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
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("field {key} is a string"))
}

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    value
        .get(key)
        .and_then(Value::as_array)
        .with_context(|| format!("field {key} is an array"))
}

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

fn read_toml(path: &Path) -> Result<toml::Table> {
    let source = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    toml::from_str(&source).with_context(|| format!("parse {}", path.display()))
}

fn xtask(cwd: &Path, args: &[&str]) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(args)
        .current_dir(cwd)
        .output()
        .context("start the xtask binary")
}

fn set<'a>(names: impl IntoIterator<Item = &'a str>) -> BTreeSet<String> {
    names.into_iter().map(str::to_owned).collect()
}

#[test]
fn workspace_members_are_the_eighteen_spec_crates() -> Result<()> {
    let graph = Graph::load()?;
    assert_eq!(
        graph.members.keys().cloned().collect::<BTreeSet<_>>(),
        set(MEMBERS)
    );

    for (name, package) in &graph.members {
        let manifest = PathBuf::from(text(package, "manifest_path")?);
        let relative = manifest.strip_prefix(&graph.root)?;
        assert_eq!(relative, Path::new("crates").join(name).join("Cargo.toml"));
        assert_eq!(text(package, "edition")?, "2024", "{name} edition");

        let table = read_toml(&manifest)?;
        let inherits = table
            .get("lints")
            .and_then(|lints| lints.get("workspace"))
            .and_then(toml::Value::as_bool)
            == Some(true);
        assert_eq!(
            inherits,
            name != "eawf-platform",
            "{name}: [lints] workspace = true"
        );
    }

    let platform = read_toml(&graph.root.join("crates/eawf-platform/Cargo.toml"))?;
    let unsafe_level = platform
        .get("lints")
        .and_then(|lints| lints.get("rust"))
        .and_then(|rust| rust.get("unsafe_code"))
        .and_then(toml::Value::as_str);
    assert_eq!(unsafe_level, Some("deny"));

    let cargo = read_toml(&graph.root.join("Cargo.toml"))?;
    let workspace = cargo
        .get("workspace")
        .context("the root has a [workspace] table")?;
    assert_eq!(
        workspace.get("resolver").and_then(toml::Value::as_str),
        Some("3")
    );
    let members = workspace.get("members").and_then(toml::Value::as_array);
    assert_eq!(members, Some(&vec![toml::Value::from("crates/*")]));
    let edition = workspace
        .get("package")
        .and_then(|package| package.get("edition"))
        .and_then(toml::Value::as_str);
    assert_eq!(edition, Some("2024"));

    let toolchain = read_toml(&graph.root.join("rust-toolchain.toml"))?;
    let channel = toolchain
        .get("toolchain")
        .and_then(|toolchain| toolchain.get("channel"))
        .and_then(toml::Value::as_str);
    assert_eq!(channel, Some("1.100.1"));
    Ok(())
}

#[test]
fn crate_graph_keeps_the_spec_direction() -> Result<()> {
    let graph = Graph::load()?;
    let linked = [Kind::Normal, Kind::Build];

    assert_eq!(
        graph.declared_names("eawf-hook", &[Kind::Normal])?,
        set(["eawf-layout", "serde_json"])
    );

    for member in graph.members.keys() {
        if graph
            .declared_names(member, &[Kind::Normal])?
            .contains("tokio")
        {
            assert!(
                ["eawf-hub", "eawf-ui"].contains(&member.as_str()),
                "{member} links tokio"
            );
        }
    }

    for member in ["eawf-cli", "eawf-ui"] {
        assert!(
            !graph.normal_closure(member)?.contains("eawf-hub"),
            "{member} reaches eawf-hub"
        );
    }

    assert!(array(graph.member("eawf-layout")?, "dependencies")?.is_empty());
    assert!(array(graph.member("eawf-jail-relay")?, "dependencies")?.is_empty());

    // The jail-off backend reaches only test builds of the hub.
    for member in graph.members.keys() {
        for dependency in graph.declared(member, &linked)? {
            if text(dependency, "name")? == "eawf-jail" {
                let features = array(dependency, "features")?;
                assert!(
                    !features.iter().any(|feature| feature == "jail-off"),
                    "{member} links eawf-jail with jail-off"
                );
            }
        }
    }
    let hub_dev_jail_off = graph
        .declared("eawf-hub", &[Kind::Dev])?
        .into_iter()
        .filter(|dependency| dependency.get("name").and_then(Value::as_str) == Some("eawf-jail"))
        .any(|dependency| {
            dependency
                .get("features")
                .and_then(Value::as_array)
                .is_some_and(|features| features.iter().any(|feature| feature == "jail-off"))
        });
    assert!(hub_dev_jail_off, "eawf-hub tests enable jail-off");

    let workspace: BTreeSet<String> = set(MEMBERS);
    for leaf in LEAVES {
        let inner = &graph.declared_names(leaf, &linked)? & &workspace;
        assert!(inner.is_empty(), "leaf {leaf} depends on {inner:?}");
    }
    for member in MID_TIER {
        let mut allowed = set(LEAVES);
        // The store reads the merged configuration layers it persists.
        if member == "eawf-store" {
            allowed.insert("eawf-config".to_owned());
        }
        // The jail judges by the tier 1 rule table of the hook's library.
        if member == "eawf-jail" {
            allowed.insert("eawf-hook".to_owned());
        }
        let inner = &graph.declared_names(member, &linked)? & &workspace;
        let outside: Vec<_> = inner.difference(&allowed).collect();
        assert!(outside.is_empty(), "{member} depends on {outside:?}");
    }

    let testkit_hub: Vec<Kind> = graph
        .declared("eawf-testkit", &[Kind::Normal, Kind::Dev, Kind::Build])?
        .into_iter()
        .filter(|dependency| dependency.get("name").and_then(Value::as_str) == Some("eawf-hub"))
        .map(Kind::of)
        .collect::<Result<_>>()?;
    assert_eq!(testkit_hub, vec![Kind::Dev]);
    assert!(!graph.normal_closure("eawf-testkit")?.contains("eawf-hub"));

    // Kahn's algorithm over the linked edges: a member left over sits on
    // a cycle. Dev edges stay out, as Cargo builds a dev-only cycle.
    let mut edges: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for member in &workspace {
        let deps = graph.declared_names(member, &linked)?;
        edges.insert(member.clone(), &deps & &workspace);
    }
    let mut remaining = edges.clone();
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
    assert!(
        remaining.is_empty(),
        "members on a cycle: {:?}",
        remaining.keys()
    );
    Ok(())
}

#[test]
fn planned_dependencies_sit_in_their_assigned_crates() -> Result<()> {
    let graph = Graph::load()?;
    let every_kind = [Kind::Normal, Kind::Dev, Kind::Build];

    for (member, normal, dev) in PLANNED {
        let declared = graph.declared_names(member, &[Kind::Normal])?;
        let missing: Vec<_> = set(normal.iter().copied())
            .difference(&declared)
            .cloned()
            .collect();
        assert!(missing.is_empty(), "{member} lacks {missing:?}");
        let declared = graph.declared_names(member, &[Kind::Dev])?;
        let missing: Vec<_> = set(dev.iter().copied())
            .difference(&declared)
            .cloned()
            .collect();
        assert!(missing.is_empty(), "{member} lacks dev {missing:?}");
    }

    for member in graph.members.keys() {
        for dependency in graph.declared(member, &every_kind)? {
            let name = text(dependency, "name")?;
            if let Some((_, owners)) = PLACEMENT.iter().find(|(crate_name, _)| *crate_name == name)
            {
                assert!(
                    owners.contains(&member.as_str()),
                    "{member} declares {name}"
                );
            }
            if name == "windows-sys" || name == "mxc-sdk" {
                assert_eq!(
                    dependency.get("target").and_then(Value::as_str),
                    Some("cfg(windows)"),
                    "{name} is for Windows targets only"
                );
            }
            if name == "mxc-sdk" {
                assert_eq!(text(dependency, "req")?, "=1.3.0", "mxc-sdk is pinned");
            }
            if name == "ratatui" {
                assert_eq!(
                    dependency
                        .get("uses_default_features")
                        .and_then(Value::as_bool),
                    Some(false),
                    "ratatui has its default features off"
                );
            }
        }
    }

    assert!(!graph.names.values().any(|name| name == "serde_yaml"));
    let hook = graph.normal_closure("eawf-hook")?;
    assert!(!hook.contains("rusqlite") && !hook.contains("libsqlite3-sys"));

    let workspace = set(MEMBERS);
    for (member, package) in &graph.members {
        let manifest = read_toml(Path::new(text(package, "manifest_path")?))?;
        let mut tables: Vec<&toml::Value> = Vec::new();
        let sections = ["dependencies", "dev-dependencies", "build-dependencies"];
        tables.extend(sections.iter().filter_map(|section| manifest.get(*section)));
        for target in manifest
            .get("target")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
        {
            tables.extend(sections.iter().filter_map(|section| target.1.get(*section)));
        }
        for table in tables {
            for (name, spec) in table.as_table().into_iter().flatten() {
                if workspace.contains(name) {
                    continue;
                }
                let inherited = spec.get("workspace").and_then(toml::Value::as_bool) == Some(true);
                assert!(inherited, "{member}: {name} sets workspace = true");
            }
        }
    }

    for (member, bin) in [
        ("eawf-cli", "eawf"),
        ("eawf-hub", "eawfd"),
        ("eawf-hook", "eawf-hook"),
        ("eawf-jail-relay", "eawf-jail-relay"),
        ("eawf-jail-probe", "eawf-jail-probe"),
    ] {
        let has_bin = array(graph.member(member)?, "targets")?
            .iter()
            .any(|target| {
                target.get("name").and_then(Value::as_str) == Some(bin)
                    && target
                        .get("kind")
                        .and_then(Value::as_array)
                        .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"))
            });
        assert!(has_bin, "{member} builds the {bin} binary");
    }
    Ok(())
}

#[test]
fn xtask_verb_stubs_cover_every_pinned_verb() -> Result<()> {
    let root = workspace_root()?;
    for (verb, module) in VERBS {
        let path = root.join("crates/xtask/src").join(module);
        assert!(path.is_file(), "{verb} lives in {}", path.display());
        let help = xtask(root, &[verb, "--help"])?;
        assert!(
            help.status.success(),
            "{verb} --help exited with {}",
            help.status
        );
    }
    assert_eq!(xtask(root, &["no-such-verb"])?.status.code(), Some(2));

    let config = read_toml(&root.join(".cargo/config.toml"))?;
    assert_eq!(config.keys().collect::<Vec<_>>(), ["alias", "env"]);
    let alias = config
        .get("alias")
        .and_then(toml::Value::as_table)
        .context("an [alias] table")?;
    assert_eq!(alias.keys().collect::<Vec<_>>(), ["xtask"]);
    assert_eq!(
        alias.get("xtask").and_then(toml::Value::as_str),
        Some("run --locked --quiet --package xtask --")
    );

    let cargo = read_toml(&root.join("Cargo.toml"))?;
    let exclude = cargo
        .get("workspace")
        .and_then(|workspace| workspace.get("exclude"))
        .and_then(toml::Value::as_array)
        .context("the workspace has an exclude list")?;
    assert!(exclude.contains(&toml::Value::from("crates/xtask/tests/fixtures")));
    Ok(())
}

#[test]
fn cargo_config_builds_mxc_sdk_with_its_required_telemetry_unrouted() -> Result<()> {
    let config = read_toml(&workspace_root()?.join(".cargo/config.toml"))?;
    let env = config
        .get("env")
        .and_then(toml::Value::as_table)
        .context("an [env] table")?;
    assert_eq!(
        env.keys().collect::<Vec<_>>(),
        ["MXC_TELEMETRY_COMPONENT_PATH"]
    );
    let entry = env
        .get("MXC_TELEMETRY_COMPONENT_PATH")
        .and_then(toml::Value::as_table)
        .context("MXC_TELEMETRY_COMPONENT_PATH is a table")?;
    assert_eq!(entry.get("value").and_then(toml::Value::as_str), Some(""));
    assert_eq!(
        entry.get("force").and_then(toml::Value::as_bool),
        Some(true)
    );
    Ok(())
}

#[test]
fn xtask_verb_stubs_print_not_built_and_exit_2() -> Result<()> {
    let root = workspace_root()?;
    let repo = common::TempRepo::init()?;
    repo.git(&["commit", "--quiet", "--allow-empty", "--message", "fixture"])?;
    for (verb, module) in VERBS {
        let message = format!("{verb}: not built");
        let source = fs::read_to_string(root.join("crates/xtask/src").join(module))?;
        // A verb whose module has been built no longer prints the stub
        // line; its own tests cover it from then on.
        if !source.contains(&format!("\"{message}\"")) {
            continue;
        }
        let output = xtask(repo.path(), &[verb])?;
        assert_eq!(output.status.code(), Some(2), "{verb} exit status");
        assert_eq!(String::from_utf8(output.stderr)?, format!("{message}\n"));
        assert!(
            output.stdout.is_empty(),
            "{verb} prints nothing on standard output"
        );
    }
    Ok(())
}
