//! Repository hygiene: every source file of a crate belongs to its module
//! tree, and the comment header of `.github/jail-paths.txt` names only jobs
//! the workflows define.
//!
//! A source file no module declares compiles nowhere, so its code is never
//! type-checked, linted or tested while it looks like part of the crate.

use std::collections::{BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use regex::Regex;
use saphyr::{LoadableYamlNode, YamlOwned};

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

/// `path` relative to `root`, with `/` separators on every platform.
fn relative(root: &Path, path: &Path) -> Result<String> {
    let rest = path
        .strip_prefix(root)
        .with_context(|| format!("{} lies under {}", path.display(), root.display()))?;
    Ok(rest
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/"))
}

/// Every `.rs` file under `dir`, recursively.
fn rust_files(dir: &Path, files: &mut BTreeSet<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("read {}", dir.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            rust_files(&path, files)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.insert(path);
        }
    }
    Ok(())
}

/// The crate roots under `src`: `lib.rs`, `main.rs`, and each binary of
/// `src/bin` as `<name>.rs` or `<name>/main.rs`.
fn crate_roots(src: &Path) -> Result<Vec<PathBuf>> {
    let mut roots: Vec<PathBuf> = ["lib.rs", "main.rs"]
        .iter()
        .map(|name| src.join(name))
        .filter(|path| path.is_file())
        .collect();
    let bin = src.join("bin");
    if bin.is_dir() {
        for entry in fs::read_dir(&bin).with_context(|| format!("read {}", bin.display()))? {
            let path = entry?.path();
            if path.is_dir() {
                roots.push(path.join("main.rs"));
            } else if path.extension().is_some_and(|ext| ext == "rs") {
                roots.push(path);
            }
        }
    }
    Ok(roots.into_iter().filter(|path| path.is_file()).collect())
}

/// The files the out-of-line `mod` declarations of `file` name. A root or
/// `mod.rs` file keeps its children beside it; any other `<name>.rs` keeps
/// them in `<name>/`. A `#[path]` attribute is relative to the folder of
/// the declaring file.
fn declared_modules(file: &Path, is_root: bool) -> Result<Vec<PathBuf>> {
    let decl = Regex::new(
        r"^\s*(?:#\[[^\]]*\]\s*)*(?:pub(?:\([^)]*\))?\s+)?mod\s+(?:r#)?([A-Za-z_][A-Za-z0-9_]*)\s*;",
    )?;
    let path_attr = Regex::new(r#"#\[path\s*=\s*"([^"]+)"\s*\]"#)?;
    let attributes_only = Regex::new(r"^\s*(?:#\[[^\]]*\]\s*)+$")?;
    let dir = file.parent().context("a source file sits in a folder")?;
    let child_dir = if is_root || file.file_name().is_some_and(|name| name == "mod.rs") {
        dir.to_path_buf()
    } else {
        dir.join(file.file_stem().context("a source file has a stem")?)
    };
    let text = fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
    let mut pending_path: Option<String> = None;
    let mut children = Vec::new();
    for line in text.lines() {
        if let Some(found) = decl.captures(line) {
            let named = path_attr
                .captures(line)
                .map(|attr| attr[1].to_owned())
                .or_else(|| pending_path.take());
            match named {
                Some(path) => children.push(dir.join(path)),
                None => {
                    let flat = child_dir.join(format!("{}.rs", &found[1]));
                    children.push(if flat.is_file() {
                        flat
                    } else {
                        child_dir.join(&found[1]).join("mod.rs")
                    });
                }
            }
            pending_path = None;
        } else if attributes_only.is_match(line) {
            if let Some(attr) = path_attr.captures(line) {
                pending_path = Some(attr[1].to_owned());
            }
        } else {
            pending_path = None;
        }
    }
    Ok(children)
}

/// The `.rs` files under `<root>/crates/*/src` that no module tree reaches,
/// as paths relative to `root`.
fn unlinked_source_files(root: &Path) -> Result<Vec<String>> {
    let crates = root.join("crates");
    let mut unlinked = Vec::new();
    for entry in fs::read_dir(&crates).with_context(|| format!("read {}", crates.display()))? {
        let src = entry?.path().join("src");
        if !src.is_dir() {
            continue;
        }
        let mut files = BTreeSet::new();
        rust_files(&src, &mut files)?;
        let mut queue: VecDeque<(PathBuf, bool)> = crate_roots(&src)?
            .into_iter()
            .map(|root| (root, true))
            .collect();
        let mut linked = BTreeSet::new();
        while let Some((file, is_root)) = queue.pop_front() {
            if !file.is_file() || !linked.insert(file.clone()) {
                continue;
            }
            for child in declared_modules(&file, is_root)? {
                queue.push_back((child, false));
            }
        }
        for file in files.difference(&linked) {
            unlinked.push(relative(root, file)?);
        }
    }
    unlinked.sort();
    Ok(unlinked)
}

#[test]
fn source_files_linked_in_the_workspace() -> Result<()> {
    assert_eq!(
        unlinked_source_files(workspace_root()?)?,
        Vec::<String>::new(),
        "declare each file in its parent module or delete it"
    );
    Ok(())
}

#[test]
fn source_files_linked_reports_an_unreferenced_file() -> Result<()> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/unlinked");
    assert_eq!(
        unlinked_source_files(&fixture)?,
        vec!["crates/demo/src/orphan.rs".to_owned()]
    );
    Ok(())
}

/// The job names a comment header calls "the <name> job".
fn named_jobs(text: &str) -> Result<BTreeSet<String>> {
    let header: Vec<&str> = text
        .lines()
        .map_while(|line| line.trim_start().strip_prefix('#'))
        .map(str::trim)
        .collect();
    let job = Regex::new(r"\b([a-z0-9][a-z0-9_-]*)\s+job\b")?;
    Ok(job
        .captures_iter(&header.join(" "))
        .map(|found| found[1].to_owned())
        .collect())
}

/// The job ids of every workflow under `.github/workflows`.
fn workflow_jobs(root: &Path) -> Result<BTreeSet<String>> {
    let dir = root.join(".github/workflows");
    let mut jobs = BTreeSet::new();
    for entry in fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
        let path = entry?.path();
        if !path
            .extension()
            .is_some_and(|ext| ext == "yaml" || ext == "yml")
        {
            continue;
        }
        let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let doc = YamlOwned::load_from_str(&text)?
            .into_iter()
            .next()
            .with_context(|| format!("{} holds a YAML document", path.display()))?;
        let table = doc
            .as_mapping_get("jobs")
            .and_then(YamlOwned::as_mapping)
            .with_context(|| format!("{} has a jobs mapping", path.display()))?;
        jobs.extend(
            table
                .keys()
                .filter_map(|key| key.as_str().map(str::to_owned)),
        );
    }
    Ok(jobs)
}

/// The jobs a header names that no workflow defines.
fn unknown_jobs(header: &str, jobs: &BTreeSet<String>) -> Result<Vec<String>> {
    Ok(named_jobs(header)?.difference(jobs).cloned().collect())
}

#[test]
fn jail_paths_header_names_only_existing_jobs() -> Result<()> {
    let root = workspace_root()?;
    let text = fs::read_to_string(root.join(".github/jail-paths.txt"))?;
    assert_eq!(
        unknown_jobs(&text, &workflow_jobs(root)?)?,
        Vec::<String>::new()
    );
    Ok(())
}

#[test]
fn jail_paths_header_reports_a_missing_job() -> Result<()> {
    let header = "# Paths whose change makes the windows-jail\n# job of gate.yaml due.\nworker/\n";
    let jobs = BTreeSet::from(["plan".to_owned()]);
    assert_eq!(
        unknown_jobs(header, &jobs)?,
        vec!["windows-jail".to_owned()]
    );
    Ok(())
}
