//! `cargo xtask deps`: checks that each new direct dependency names its owner, repository and reason.
//!
//! A commit that brings a crate into the repository must carry one body
//! line `Dependency: <name> owner=<owner> repo=<https URL> reason=<text>`
//! for it, so the supply chain of every crate is reviewable from history.
//! A crate counts as new when no manifest of the parent commit declared it.
//! Path entries and `workspace = true` entries never count: the first are
//! workspace crates and the second only reuse a `[workspace.dependencies]`
//! entry that was itself checked when it was added.

use std::collections::BTreeSet;
use std::fmt;
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail, ensure};

/// Arguments of `cargo xtask deps`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The commit the checked range starts after: every non-merge commit
    /// of `<base>..HEAD` is checked.
    #[arg(long)]
    pub base: String,
}

/// Runs `cargo xtask deps` in the repository of the current directory.
///
/// Prints one line per finding to standard output.
///
/// # Returns
///
/// Exit status 0 when every new direct dependency has its body line, 1 when
/// any finding is printed, and 2 when the base is not a commit or git or a
/// manifest cannot be read (the reason goes to standard error).
pub fn run(args: Args) -> ExitCode {
    match check(&args.base) {
        Ok(findings) if findings.is_empty() => ExitCode::SUCCESS,
        Ok(findings) => {
            for finding in &findings {
                println!("{finding}");
            }
            ExitCode::from(1)
        }
        Err(error) => {
            eprintln!("deps: {error:#}");
            ExitCode::from(2)
        }
    }
}

/// A commit that breaks the body line rule.
#[derive(Debug)]
enum Finding {
    /// The commit adds `name` and has no body line for it.
    Undeclared { commit: String, name: String },
    /// The commit has a `Dependency:` line that does not follow the format.
    Malformed { commit: String, line: String },
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Undeclared { commit, name } => write!(
                f,
                "{commit}: adds the dependency {name} without a body line \
                 `Dependency: {name} owner=<owner> repo=<https URL> reason=<text>`"
            ),
            Self::Malformed { commit, line } => write!(
                f,
                "{commit}: malformed line `{line}`, expected \
                 `Dependency: <name> owner=<owner> repo=<https URL> reason=<text>`"
            ),
        }
    }
}

/// Checks every non-merge commit of `<base>..HEAD`, oldest first.
fn check(base: &str) -> Result<Vec<Finding>> {
    let Ok(base_commit) = git(&[
        "rev-parse",
        "--verify",
        "--quiet",
        "--end-of-options",
        &format!("{base}^{{commit}}"),
    ]) else {
        bail!("{base} is not a commit");
    };
    let range = format!("{}..HEAD", base_commit.trim());
    let mut findings = Vec::new();
    for line in git(&["rev-list", "--reverse", "--no-merges", "--parents", &range])?.lines() {
        let mut ids = line.split_whitespace();
        let Some(commit) = ids.next() else { continue };
        let added = match ids.next() {
            Some(parent) => &declared(commit)? - &declared(parent)?,
            None => declared(commit)?,
        };
        if added.is_empty() {
            continue;
        }
        let mut named = BTreeSet::new();
        for line in git(&["log", "-1", "--format=%B", commit])?.lines() {
            if line.starts_with("Dependency:") {
                match parse_line(line) {
                    Some(name) => {
                        named.insert(name.to_owned());
                    }
                    None => findings.push(Finding::Malformed {
                        commit: commit.to_owned(),
                        line: line.to_owned(),
                    }),
                }
            }
        }
        findings.extend(added.difference(&named).map(|name| Finding::Undeclared {
            commit: commit.to_owned(),
            name: name.clone(),
        }));
    }
    Ok(findings)
}

/// Returns the crate name of a well-formed body line, or `None`.
fn parse_line(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("Dependency: ")?;
    let (name, rest) = rest.split_once(" owner=")?;
    let (owner, rest) = rest.split_once(" repo=")?;
    let (repo, reason) = rest.split_once(" reason=")?;
    let word = |text: &str| !text.is_empty() && !text.contains(char::is_whitespace);
    let host = repo.strip_prefix("https://")?;
    (word(name) && word(owner) && word(host) && !reason.trim().is_empty()).then_some(name)
}

/// The external crate names the manifests of `commit` declare.
///
/// Every `Cargo.toml` of the tree counts except those under a root
/// `[workspace] exclude` path, which hold fixtures rather than crates and
/// are not parsed.
fn declared(commit: &str) -> Result<BTreeSet<String>> {
    let files = git(&["ls-tree", "-r", "-z", "--name-only", commit])?;
    let paths: Vec<&str> = files
        .split('\0')
        .filter(|path| *path == "Cargo.toml" || path.ends_with("/Cargo.toml"))
        .collect();
    let root = if paths.contains(&"Cargo.toml") {
        Some(manifest(commit, "Cargo.toml")?)
    } else {
        None
    };
    let exclude = root
        .as_ref()
        .and_then(|root| root.get("workspace"))
        .and_then(|workspace| workspace.get("exclude"))
        .and_then(toml::Value::as_array);
    let excluded: Vec<String> = exclude
        .into_iter()
        .flatten()
        .filter_map(toml::Value::as_str)
        .map(|prefix| format!("{}/", prefix.trim_end_matches('/')))
        .collect();

    let mut names = BTreeSet::new();
    for path in paths {
        if path == "Cargo.toml"
            || excluded
                .iter()
                .any(|prefix| path.starts_with(prefix.as_str()))
        {
            continue;
        }
        collect_names(&manifest(commit, path)?, &mut names);
    }
    if let Some(root) = &root {
        collect_names(root, &mut names);
    }
    Ok(names)
}

/// Adds the external crate names of one manifest's dependency tables: the
/// three kinds at the top level and under each `[target.<cfg>]`, and
/// `[workspace.dependencies]`. A renamed entry counts under its `package`.
fn collect_names(manifest: &toml::Table, names: &mut BTreeSet<String>) {
    const KINDS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];
    let targets = manifest.get("target").and_then(toml::Value::as_table);
    let mut tables: Vec<&toml::Value> = KINDS
        .iter()
        .filter_map(|kind| manifest.get(*kind))
        .collect();
    for target in targets.into_iter().flat_map(toml::Table::values) {
        tables.extend(KINDS.iter().filter_map(|kind| target.get(*kind)));
    }
    let workspace = manifest.get("workspace");
    tables.extend(workspace.and_then(|workspace| workspace.get("dependencies")));
    for (key, spec) in tables
        .into_iter()
        .filter_map(toml::Value::as_table)
        .flatten()
    {
        let local = spec.get("path").is_some()
            || spec.get("workspace").and_then(toml::Value::as_bool) == Some(true);
        if !local {
            let name = spec.get("package").and_then(toml::Value::as_str);
            names.insert(name.unwrap_or(key).to_owned());
        }
    }
}

/// Reads and parses the manifest at `path` in `commit`.
fn manifest(commit: &str, path: &str) -> Result<toml::Table> {
    let source = git(&["show", &format!("{commit}:{path}")])?;
    toml::from_str(&source).with_context(|| format!("parse {path} at {commit}"))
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
        String::from_utf8_lossy(&output.stderr).trim()
    );
    String::from_utf8(output.stdout).context("git printed output that is not UTF-8")
}
