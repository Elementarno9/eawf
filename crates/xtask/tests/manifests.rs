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

/// External crates only one member may name: the platform crates, which
/// keep system calls in eawf-platform, SQLite, which only the hub's cache
/// links, and the Windows container SDK of the jail.
const OWNED: [(&str, &str); 4] = [
    ("windows-sys", "eawf-platform"),
    ("libc", "eawf-platform"),
    ("rusqlite", "eawf-hub"),
    ("mxc-sdk", "eawf-jail"),
];

/// The exact requirement on mxc-sdk; its policy fields move between minor
/// releases, so an update is a reviewed change of this line.
const MXC_SDK: &str = "=1.3.0";

/// The feature of eawf-jail that launches without a jail, for tests only.
const JAIL_OFF: &str = "jail-off";

/// The `ignored-paths` pattern that keeps cargo-shear from reporting the
/// xtask fixture trees, which Cargo never builds, as unlinked files.
const FIXTURE_PATHS: &str = "tests/fixtures/**";

/// Dependencies a member must not declare with the kinds given: zip at
/// all, and saphyr and anyhow, which only tests use, outside the
/// dev-dependencies.
const DROPPED: [(&str, &str, &[Kind]); 3] = [
    ("eawf-release", "zip", &Kind::ALL),
    ("xtask", "saphyr", &Kind::LINKED),
    ("eawf-hub", "anyhow", &Kind::LINKED),
];

/// The windows-sys features eawf-platform enables for named pipes, security
/// descriptors and their access lists, threads and tokens, the registry,
/// job objects, window stations and the memory status.
const WINDOWS_FEATURES: [&str; 8] = [
    "Win32_Security",
    "Win32_Security_Authorization",
    "Win32_System_JobObjects",
    "Win32_System_Pipes",
    "Win32_System_Registry",
    "Win32_System_StationsAndDesktops",
    "Win32_System_SystemInformation",
    "Win32_System_Threading",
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
            "eawf-model",
            "eawf-layout",
            "eawf-config",
            "eawf-store",
            "eawf-platform",
            "eawf-git",
            "eawf-jail",
            "rusqlite",
            "tokio",
            "tracing",
            "tracing-subscriber",
            "serde",
            "serde_json",
            "thiserror",
        ],
        &["eawf-testkit", "eawf-jail", "tempfile", "tokio", "anyhow"],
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
            "eawf-jail",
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
const SHEAR_IGNORED: [(&str, &[(&str, &str)]); 12] = [
    (
        "eawf-cli",
        &[
            ("anyhow", "planned; no code uses it yet"),
            (
                "clap_complete",
                "planned shell completions; no code uses it yet",
            ),
            (
                "eawf-jail",
                "planned for the jail item of setup; no code uses it yet",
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
        &[
            (
                "eawf-model",
                "planned for the trailer commit; no code uses it yet",
            ),
            ("tempfile", "planned commit tests; no test uses it yet"),
        ],
    ),
    (
        "eawf-hub",
        &[
            ("eawf-jail", "planned Run launch; no code uses it yet"),
            ("rusqlite", "planned cache database; no code uses it yet"),
        ],
    ),
    (
        "eawf-jail",
        &[
            ("eawf-layout", "the jail policy compiler has no code yet"),
            ("eawf-model", "the jail policy compiler has no code yet"),
            ("eawf-platform", "the jail policy compiler has no code yet"),
            ("sha2", "the policy digest has no code yet"),
        ],
    ),
    (
        "eawf-jail-probe",
        &[
            ("eawf-model", "the probe worker has no code yet"),
            ("serde_json", "the probe worker has no code yet"),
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

    /// Each declaration of `dependency` with one of `kinds`, with the
    /// target it is under, if any.
    fn specs(&self, kinds: &[Kind], dependency: &str) -> Vec<(Option<&str>, &toml::Value)> {
        kinds
            .iter()
            .flat_map(|kind| self.tables(*kind))
            .filter_map(|(target, table)| table.get(dependency).map(|spec| (target, spec)))
            .collect()
    }

    /// The feature lists of `[features]`, by feature name; empty without
    /// the table.
    fn features(&self) -> BTreeMap<&str, BTreeSet<&str>> {
        self.table
            .get("features")
            .and_then(toml::Value::as_table)
            .into_iter()
            .flatten()
            .map(|(feature, enables)| (feature.as_str(), strings(Some(enables))))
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

/// The strings of `value` when it is an array; empty otherwise.
fn strings(value: Option<&toml::Value>) -> BTreeSet<&str> {
    value
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .collect()
}

/// Whether a member's `spec` inherits its entry of
/// `[workspace.dependencies]`.
fn inherits(spec: &toml::Value) -> bool {
    spec.get("workspace").and_then(toml::Value::as_bool) == Some(true)
}

/// The entry of `dependency` in `[workspace.dependencies]`.
fn workspace_spec<'a>(workspace: &'a toml::Table, dependency: &str) -> Option<&'a toml::Value> {
    workspace
        .get("workspace")
        .and_then(|workspace| workspace.get("dependencies"))
        .and_then(|dependencies| dependencies.get(dependency))
}

/// The version requirement a member's `spec` of `dependency` sets, read
/// from the workspace entry when it inherits one.
fn requirement<'a>(
    workspace: &'a toml::Table,
    dependency: &str,
    spec: &'a toml::Value,
) -> Option<&'a str> {
    let spec = if inherits(spec) {
        workspace_spec(workspace, dependency)?
    } else {
        spec
    };
    spec.as_str()
        .or_else(|| spec.get("version").and_then(toml::Value::as_str))
}

/// The features a member's `spec` of `dependency` enables, those of the
/// workspace entry it inherits included.
fn enabled<'a>(
    workspace: &'a toml::Table,
    dependency: &str,
    spec: &'a toml::Value,
) -> BTreeSet<&'a str> {
    let mut features = strings(spec.get("features"));
    if inherits(spec) {
        features.extend(strings(
            workspace_spec(workspace, dependency).and_then(|entry| entry.get("features")),
        ));
    }
    features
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
/// Tokio, neither the command line nor the console reaches the hub, each
/// crate of [`OWNED`] is named by its owner only, the relay declares no
/// dependency, mxc-sdk is pinned to [`MXC_SDK`] for Windows only, the
/// jail-off feature exists, is off by default and is enabled through no
/// linked edge, leaves and the middle tier point only down, eawf-testkit
/// takes the hub as a dev-dependency only, the linked edges form no cycle,
/// and the dropped dependencies stay dropped. Empty when every rule holds.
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
        for (owned, owner) in OWNED {
            if every.contains(owned) && name != owner {
                violations.push(format!("{name} names {owned}"));
            }
        }
        if name == "eawf-jail-relay" && !every.is_empty() {
            violations.push(format!("eawf-jail-relay declares {every:?}"));
        }
        for (target, spec) in member.specs(&Kind::ALL, "mxc-sdk") {
            if target != Some("cfg(windows)") {
                violations.push(format!(
                    "{name} declares mxc-sdk for {}",
                    target.unwrap_or("every target")
                ));
            }
            let required = requirement(workspace, "mxc-sdk", spec);
            if required != Some(MXC_SDK) {
                violations.push(format!(
                    "{name} requires mxc-sdk {required:?}, not {MXC_SDK:?}"
                ));
            }
        }
        // A release build carries only the normal and build edges, so the
        // jail-off backend stays out of it unless one of them asks for it.
        let jail_off_linked = member
            .specs(&Kind::LINKED, "eawf-jail")
            .into_iter()
            .any(|(_, spec)| enabled(workspace, "eawf-jail", spec).contains(JAIL_OFF))
            || member.features().values().any(|enables| {
                enables.contains(format!("eawf-jail/{JAIL_OFF}").as_str())
                    || enables.contains(format!("eawf-jail?/{JAIL_OFF}").as_str())
            });
        if jail_off_linked {
            violations.push(format!(
                "{name} enables {JAIL_OFF} of eawf-jail outside its dev-dependencies"
            ));
        }
        if name == "eawf-jail" {
            let features = member.features();
            if !features.contains_key(JAIL_OFF) {
                violations.push(format!("eawf-jail declares no {JAIL_OFF} feature"));
            }
            if features
                .get("default")
                .is_some_and(|enables| enables.contains(JAIL_OFF))
            {
                violations.push(format!("eawf-jail enables {JAIL_OFF} by default"));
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
/// that has no manifest, the test features the hub's dev-dependencies do
/// not enable, and the platform crates eawf-platform does not declare for
/// their target with the planned windows-sys features. Empty when every
/// plan holds.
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
        if name == "eawf-hub" {
            // Hub tests launch Runs without a jail and drive admission on a
            // paused clock.
            for (dependency, feature) in [("eawf-jail", JAIL_OFF), ("tokio", "test-util")] {
                let enabled = member
                    .specs(&[Kind::Dev], dependency)
                    .into_iter()
                    .any(|(_, spec)| strings(spec.get("features")).contains(feature));
                if !enabled {
                    violations.push(format!(
                        "eawf-hub enables no {feature} of {dependency} in its dev-dependencies"
                    ));
                }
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
/// does not declare, and an xtask manifest whose `ignored-paths` leaves its
/// fixture trees to be reported as unlinked files; empty when every
/// ignored name is a dependency and the fixtures are ignored.
///
/// # Errors
///
/// Fails when an ignore list is not an array of strings.
fn ignore_violations(members: &[Manifest]) -> Result<Vec<String>> {
    let mut violations = Vec::new();
    for member in members {
        if member.name == "xtask" {
            let paths = strings(
                member
                    .table
                    .get("package")
                    .and_then(|package| package.get("metadata"))
                    .and_then(|metadata| metadata.get("cargo-shear"))
                    .and_then(|shear| shear.get("ignored-paths")),
            );
            if !paths.contains(FIXTURE_PATHS) {
                violations.push(format!(
                    "xtask: cargo-shear ignored-paths lacks {FIXTURE_PATHS}"
                ));
            }
        }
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

/// `violations` in name order, so a check reads as a set of findings.
fn sorted(mut violations: Vec<String>) -> Vec<String> {
    violations.sort();
    violations
}

#[test]
fn manifest_graph_refuses_sqlite_and_the_container_sdk_outside_their_owners() -> Result<()> {
    let (workspace, members) = committed()?;
    // A store that links SQLite, a jail that takes the container SDK on
    // every target at a version off the pin, and a command line that
    // names the SDK at all: each breaks one ownership rule.
    let store = Manifest::parse(
        "eawf-store",
        "[dependencies]\neawf-config = {}\nrusqlite = { workspace = true }\n",
    )?;
    let jail = Manifest::parse(
        "eawf-jail",
        "[dependencies]\nmxc-sdk = \"1.2.0\"\n[features]\njail-off = []\n",
    )?;
    let cli = Manifest::parse(
        "eawf-cli",
        "[target.'cfg(windows)'.dependencies]\nmxc-sdk = \"=1.3.0\"\n",
    )?;
    let members = with(with(with(members, store), jail), cli);
    assert_eq!(
        sorted(graph_violations(&workspace, &members)),
        vec![
            "eawf-cli names mxc-sdk".to_owned(),
            "eawf-jail declares mxc-sdk for every target".to_owned(),
            "eawf-jail requires mxc-sdk Some(\"1.2.0\"), not \"=1.3.0\"".to_owned(),
            "eawf-store names rusqlite".to_owned(),
        ]
    );

    // A requirement inherited from the workspace entry is read there.
    let (mut workspace, members) = committed()?;
    workspace
        .get_mut("workspace")
        .and_then(|workspace| workspace.get_mut("dependencies"))
        .and_then(toml::Value::as_table_mut)
        .context("the workspace has dependencies")?
        .insert("mxc-sdk".to_owned(), "1.2.0".into());
    let jail = Manifest::parse(
        "eawf-jail",
        "[target.'cfg(windows)'.dependencies]\nmxc-sdk = { workspace = true }\n\
         [features]\njail-off = []\n",
    )?;
    assert_eq!(
        graph_violations(&workspace, &with(members, jail)),
        vec!["eawf-jail requires mxc-sdk Some(\"1.2.0\"), not \"=1.3.0\"".to_owned()]
    );
    Ok(())
}

#[test]
fn manifest_graph_refuses_a_relay_dependency_and_jail_off_on_a_linked_edge() -> Result<()> {
    let (workspace, members) = committed()?;
    let relay = Manifest::parse("eawf-jail-relay", "[dependencies]\nserde_json = {}\n")?;
    let ui = Manifest::parse(
        "eawf-ui",
        "[features]\nunjailed = [\"eawf-jail/jail-off\"]\n",
    )?;
    let jail = Manifest::parse(
        "eawf-jail",
        "[features]\ndefault = [\"jail-off\"]\njail-off = []\n",
    )?;
    let changed = with(with(with(members, relay), ui), jail);
    assert_eq!(
        sorted(graph_violations(&workspace, &changed)),
        vec![
            "eawf-jail enables jail-off by default".to_owned(),
            "eawf-jail-relay declares {\"serde_json\"}".to_owned(),
            "eawf-ui enables jail-off of eawf-jail outside its dev-dependencies".to_owned(),
        ]
    );
    let bare = Manifest::parse("eawf-jail", "[dependencies]\n")?;
    assert_eq!(
        graph_violations(&workspace, &with(committed()?.1, bare)),
        vec!["eawf-jail declares no jail-off feature".to_owned()]
    );
    Ok(())
}

#[test]
fn manifest_graph_refuses_jail_off_inherited_from_the_workspace_entry() -> Result<()> {
    let (mut workspace, members) = committed()?;
    workspace
        .get_mut("workspace")
        .and_then(|workspace| workspace.get_mut("dependencies"))
        .and_then(|dependencies| dependencies.get_mut("eawf-jail"))
        .and_then(toml::Value::as_table_mut)
        .context("the workspace names eawf-jail")?
        .insert(
            "features".to_owned(),
            toml::Value::Array(vec![JAIL_OFF.into()]),
        );
    assert_eq!(
        graph_violations(&workspace, &members),
        vec![
            "eawf-cli enables jail-off of eawf-jail outside its dev-dependencies".to_owned(),
            "eawf-hub enables jail-off of eawf-jail outside its dev-dependencies".to_owned(),
        ]
    );
    Ok(())
}

#[test]
fn manifest_shear_ignores_misplaced_refuses_the_linked_anyhow_of_an_earlier_hub() -> Result<()> {
    // The hub's manifest kept anyhow as a normal dependency only tests use,
    // and hid cargo-shear's finding behind its ignore list.
    let (workspace, members) = committed()?;
    let hub = Manifest::parse(
        "eawf-hub",
        "[package.metadata.cargo-shear]\nignored = [\"anyhow\"]\n\
         [dependencies]\nanyhow = { workspace = true }\n",
    )?;
    assert_eq!(
        graph_violations(&workspace, &with(members, hub)),
        vec!["eawf-hub declares anyhow".to_owned()]
    );
    Ok(())
}

#[test]
fn manifest_shear_ignores_unused_refuses_the_model_ignore_of_an_earlier_release_crate() -> Result<()>
{
    let release = Manifest::parse(
        "eawf-release",
        "[package.metadata.cargo-shear]\n\
         ignored = [\"base64\", \"eawf-git\", \"eawf-model\", \"flate2\"]\n\
         [dependencies]\nbase64 = {}\neawf-git = {}\neawf-model = {}\nflate2 = {}\n",
    )?;
    let violations = use_violations(&release, &workspace_root()?.join("crates/eawf-release"))?;
    assert_eq!(
        violations,
        vec![
            "eawf-release: cargo-shear ignores eawf-model, which src/repo_config.rs uses"
                .to_owned()
        ]
    );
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
    // That manifest also predates the fixture pattern in ignored-paths.
    let xtask = Manifest::parse("xtask", &read(&fixture("xtask-undeclared-ignore.toml"))?)?;
    assert_eq!(
        ignore_violations(&[xtask])?,
        vec![
            "xtask: cargo-shear ignored-paths lacks tests/fixtures/**".to_owned(),
            "xtask: cargo-shear ignores saphyr, which it does not declare".to_owned(),
        ]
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
    assert_eq!(violations.len(), 7, "{violations:?}");
    assert_eq!(
        violations[0],
        "eawf-platform does not declare libc for cfg(unix)"
    );
    assert_eq!(
        violations[1],
        "eawf-platform enables no windows-sys features \
         [\"Win32_Security_Authorization\", \"Win32_System_JobObjects\", \
         \"Win32_System_Registry\", \"Win32_System_StationsAndDesktops\", \
         \"Win32_System_SystemInformation\", \"Win32_System_Threading\"] for cfg(windows)"
    );
    assert!(
        violations[2].starts_with("eawf-hub lacks dependencies [\"eawf-config\""),
        "{violations:?}"
    );
    assert_eq!(
        violations[3],
        "eawf-hub lacks dev-dependencies \
         [\"anyhow\", \"eawf-jail\", \"eawf-testkit\", \"tempfile\", \"tokio\"]"
    );
    assert_eq!(
        violations[4..6],
        [
            "eawf-hub enables no jail-off of eawf-jail in its dev-dependencies".to_owned(),
            "eawf-hub enables no test-util of tokio in its dev-dependencies".to_owned(),
        ]
    );
    assert_eq!(violations[6], "eawf-reflect has no manifest");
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
