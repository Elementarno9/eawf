//! `cargo xtask affected`: selects the crates a change affects, so the fast
//! lane tests only the changed crates and the crates that depend on them.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, ensure};
use serde_json::Value;

/// Root files whose change can alter the build of every crate.
const WORKSPACE_FILES: [&str; 4] = [
    "Cargo.lock",
    "Cargo.toml",
    "clippy.toml",
    "rust-toolchain.toml",
];

/// Root folders outside every crate, each with the crates whose tests
/// exercise it: the worker tree is bundled and run by the hub's tests and
/// checked by the xtask worker tests.
const TESTED_BY: [(&str, [&str; 2]); 1] = [("worker", ["eawf-hub", "xtask"])];

/// Arguments of `cargo xtask affected`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The ref to compare with: the change is the diff `<BASE>...HEAD`.
    #[arg(long)]
    base: String,
    /// How to print the selected crates.
    #[arg(long, value_enum, default_value_t = Format::List)]
    format: Format,
}

/// The output forms of `cargo xtask affected`.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
enum Format {
    /// One crate name per line.
    List,
    /// The `-p <crate>` arguments of `cargo nextest run`, on one line.
    Nextest,
}

/// Runs `cargo xtask affected` in the current directory, which must lie in
/// the git repository and the Cargo workspace.
///
/// Prints the selected crates sorted by name, and nothing when the change
/// selects none.
///
/// Returns exit status 0 on success, or 2 when the base ref is unknown, git
/// or `cargo metadata` fails, their output cannot be read, or a changed
/// folder's testing crate is not a workspace member; a usage error exits 2
/// from the argument parser.
pub fn run(args: Args) -> ExitCode {
    match select(&args.base) {
        Ok(crates) => {
            print(&crates, args.format);
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("affected: {error:#}");
            ExitCode::from(2)
        }
    }
}

fn print(crates: &BTreeSet<String>, format: Format) {
    if crates.is_empty() {
        return;
    }
    match format {
        Format::List => {
            for name in crates {
                println!("{name}");
            }
        }
        Format::Nextest => {
            let pairs: Vec<String> = crates.iter().map(|name| format!("-p {name}")).collect();
            println!("{}", pairs.join(" "));
        }
    }
}

/// The crates to test for the diff `<base>...HEAD`.
fn select(base: &str) -> Result<BTreeSet<String>> {
    let range = format!("{base}...HEAD");
    let changed: Vec<String> = git(&["diff", "--name-only", "-z", &range])?
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_owned)
        .collect();
    // A state-only change runs no tests, so it needs no cargo metadata.
    if changed
        .iter()
        .all(|path| Path::new(path).starts_with(".ea"))
    {
        return Ok(BTreeSet::new());
    }

    let toplevel = PathBuf::from(git(&["rev-parse", "--show-toplevel"])?.trim_end());
    let toplevel = canonical(&toplevel)?;
    let workspace = Workspace::load()?;
    let in_workspace: Vec<PathBuf> = changed
        .iter()
        .filter_map(|path| {
            toplevel
                .join(path)
                .strip_prefix(&workspace.root)
                .ok()
                .map(Path::to_path_buf)
        })
        .collect();

    let touches_every_crate = in_workspace.iter().any(|path| {
        WORKSPACE_FILES.iter().any(|file| path == Path::new(file)) || path.starts_with(".config")
    });
    if touches_every_crate {
        return Ok(workspace.members.into_values().collect());
    }

    let mut selected = BTreeSet::new();
    let mut queue: Vec<String> = in_workspace
        .iter()
        .filter_map(|path| workspace.owner(path))
        .collect();
    for (folder, testers) in TESTED_BY {
        if in_workspace.iter().any(|path| path.starts_with(folder)) {
            for name in testers {
                queue.push(workspace.id(name).with_context(|| {
                    format!("{folder}/ is tested by {name}, which is not a workspace member")
                })?);
            }
        }
    }
    while let Some(id) = queue.pop() {
        if !selected.insert(id.clone()) {
            continue;
        }
        queue.extend(workspace.dependents.get(&id).into_iter().flatten().cloned());
    }
    Ok(selected
        .iter()
        .filter_map(|id| workspace.members.get(id).cloned())
        .collect())
}

/// The workspace members and their reverse dependency edges, as
/// `cargo metadata` resolves them.
struct Workspace {
    /// The canonical workspace root.
    root: PathBuf,
    /// Member names by package id.
    members: BTreeMap<String, String>,
    /// Member folders relative to the root, by package id.
    folders: BTreeMap<String, PathBuf>,
    /// The members that depend on a member through any dependency kind, by
    /// package id.
    dependents: BTreeMap<String, BTreeSet<String>>,
}

impl Workspace {
    fn load() -> Result<Self> {
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
        let output = Command::new(cargo)
            .args(["metadata", "--format-version", "1", "--locked"])
            .output()
            .context("start cargo metadata")?;
        ensure!(
            output.status.success(),
            "cargo metadata exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim_end()
        );
        let metadata: Value =
            serde_json::from_slice(&output.stdout).context("parse the cargo metadata output")?;

        let reported_root = PathBuf::from(text(&metadata, "workspace_root")?);
        let ids: BTreeSet<&str> = array(&metadata, "workspace_members")?
            .iter()
            .map(|id| id.as_str().context("a workspace member id is a string"))
            .collect::<Result<_>>()?;
        let mut members = BTreeMap::new();
        let mut folders = BTreeMap::new();
        for package in array(&metadata, "packages")? {
            let id = text(package, "id")?;
            if !ids.contains(id) {
                continue;
            }
            let manifest = Path::new(text(package, "manifest_path")?);
            let folder = manifest
                .parent()
                .and_then(|folder| folder.strip_prefix(&reported_root).ok())
                .with_context(|| format!("{} lies in the workspace root", manifest.display()))?;
            members.insert(id.to_owned(), text(package, "name")?.to_owned());
            folders.insert(id.to_owned(), folder.to_path_buf());
        }

        let mut dependents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let resolve = metadata
            .get("resolve")
            .context("cargo metadata has a resolve graph")?;
        for node in array(resolve, "nodes")? {
            let id = text(node, "id")?;
            if !ids.contains(id) {
                continue;
            }
            for dependency in array(node, "deps")? {
                let target = text(dependency, "pkg")?;
                if ids.contains(target) {
                    dependents
                        .entry(target.to_owned())
                        .or_default()
                        .insert(id.to_owned());
                }
            }
        }
        Ok(Self {
            root: canonical(&reported_root)?,
            members,
            folders,
            dependents,
        })
    }

    /// The package id of the member named `name`; `None` when no member has
    /// that name.
    fn id(&self, name: &str) -> Option<String> {
        self.members
            .iter()
            .find(|(_, member)| *member == name)
            .map(|(id, _)| id.clone())
    }

    /// The id of the member whose folder holds `path`, the innermost one when
    /// folders nest; `None` for a path outside every member.
    fn owner(&self, path: &Path) -> Option<String> {
        self.folders
            .iter()
            .filter(|(_, folder)| path.starts_with(folder))
            .max_by_key(|(_, folder)| folder.components().count())
            .map(|(id, _)| id.clone())
    }
}

/// Runs git with `args` in the current directory and returns its standard
/// output.
fn git(args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .args(args)
        .output()
        .with_context(|| format!("start git {}", args.join(" ")))?;
    ensure!(
        output.status.success(),
        "git {} exited with {}: {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim_end()
    );
    String::from_utf8(output.stdout).context("git printed output that is not UTF-8")
}

/// `path` with symbolic links resolved, so git and cargo paths compare
/// equal however each spells the same folder.
fn canonical(path: &Path) -> Result<PathBuf> {
    fs::canonicalize(path).with_context(|| format!("resolve {}", path.display()))
}

fn text<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("cargo metadata field {key} is a string"))
}

fn array<'a>(value: &'a Value, key: &str) -> Result<&'a Vec<Value>> {
    value
        .get(key)
        .and_then(Value::as_array)
        .with_context(|| format!("cargo metadata field {key} is an array"))
}
