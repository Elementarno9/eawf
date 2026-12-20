//! The instance registry file: it round-trips through its closed model, a
//! file breaking that model is refused naming line and column, and a write
//! replaces the file whole without leaving a temporary file behind.

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use eawf_store::registry::{Registry, RegistryError, RepoEntry, RepoId, Workspace};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn Error>>;

/// A registry of two repositories, one of them in a workspace.
fn sample(root: &Path) -> Result<Registry, Box<dyn Error>> {
    let entry = |code: &str, workspace: Option<&str>| -> Result<RepoEntry, Box<dyn Error>> {
        let main_root = root.join(code.to_lowercase());
        Ok(RepoEntry {
            code: code.parse()?,
            repo_id: "0123456789abcdef".parse()?,
            common_dir: Some(main_root.join(".git")),
            main_root,
            workspace: workspace.map(str::parse).transpose()?,
            registered_at: "2026-12-20T10:00:00Z".parse()?,
        })
    };
    let mut repos = BTreeMap::new();
    repos.insert("ABC".to_owned(), entry("ABC", Some("GRP"))?);
    repos.insert("DEF".to_owned(), entry("DEF", None)?);
    let mut workspaces = BTreeMap::new();
    workspaces.insert(
        "GRP".to_owned(),
        Workspace {
            key: "GRP".parse()?,
            title: Some("Group".to_owned()),
            charter: Some("Hold the group's work.".to_owned()),
            members: vec!["ABC".parse()?],
        },
    );
    Ok(Registry {
        format: Default::default(),
        repos,
        workspaces,
    })
}

/// The file names in `dir`, sorted.
fn names(dir: &Path) -> Result<Vec<String>, Box<dyn Error>> {
    let mut names = fs::read_dir(dir)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<Vec<_>, std::io::Error>>()?;
    names.sort();
    Ok(names)
}

/// Writes `value` pretty-printed as the registry file in `dir`.
fn write_json(dir: &Path, value: &Value) -> Result<PathBuf, Box<dyn Error>> {
    let path = dir.join("registry.json");
    fs::write(&path, serde_json::to_string_pretty(value)?)?;
    Ok(path)
}

/// The sample registry as JSON, for tests that break one part of it.
fn sample_json(root: &Path) -> Result<Value, Box<dyn Error>> {
    Ok(serde_json::to_value(sample(root)?)?)
}

/// Reads `path` and returns the line and column of its refusal.
fn refusal_position(path: &Path) -> Result<(usize, usize), Box<dyn Error>> {
    match Registry::read(path) {
        Err(RegistryError::Parse { line, column, .. }) => Ok((line, column)),
        other => Err(format!("expected a parse refusal, got {other:?}").into()),
    }
}

#[test]
fn registry_file_round_trips_through_the_closed_model() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("registry.json");
    let registry = sample(dir.path())?;
    registry.write(&path)?;
    assert_eq!(Registry::read(&path)?, registry);
    let text = fs::read_to_string(&path)?;
    assert!(text.contains("\"format\": 2"), "{text}");
    assert!(text.ends_with('\n'));
    Ok(())
}

#[test]
fn registry_file_missing_reads_as_an_empty_registry() -> TestResult {
    let dir = tempfile::tempdir()?;
    let registry = Registry::read(&dir.path().join("registry.json"))?;
    assert_eq!(registry, Registry::default());
    assert!(registry.repos.is_empty() && registry.workspaces.is_empty());
    Ok(())
}

#[test]
fn registry_file_with_an_unknown_field_is_refused_naming_line_and_column() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut value = sample_json(dir.path())?;
    value["repos"]["ABC"]["path"] = json!("/elsewhere");
    let path = write_json(dir.path(), &value)?;
    let (line, column) = refusal_position(&path)?;
    let text = fs::read_to_string(&path)?;
    let field_line = text
        .lines()
        .position(|row| row.contains("\"path\""))
        .ok_or("no path line")?;
    assert_eq!(line, field_line + 1);
    assert!(column > 0);
    Ok(())
}

#[test]
fn registry_file_with_a_syntax_error_is_refused_naming_line_and_column() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("registry.json");
    fs::write(&path, "{\n  \"format\": 2,\n  \"repos\": {,\n}\n")?;
    assert_eq!(refusal_position(&path)?, (3, 13));
    Ok(())
}

#[test]
fn registry_file_with_a_missing_field_or_another_format_is_refused() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut missing = sample_json(dir.path())?;
    missing["workspaces"]["GRP"]
        .as_object_mut()
        .ok_or("no workspace")?
        .remove("charter");
    refusal_position(&write_json(dir.path(), &missing)?)?;
    let mut null_dropped = sample_json(dir.path())?;
    null_dropped["repos"]["DEF"]
        .as_object_mut()
        .ok_or("no repository")?
        .remove("workspace");
    refusal_position(&write_json(dir.path(), &null_dropped)?)?;
    for format in [json!(1), json!(3), json!("2")] {
        let mut value = sample_json(dir.path())?;
        value["format"] = format;
        refusal_position(&write_json(dir.path(), &value)?)?;
    }
    Ok(())
}

#[test]
fn registry_file_refuses_records_filed_under_another_key() -> TestResult {
    let dir = tempfile::tempdir()?;
    let mut repo = sample_json(dir.path())?;
    repo["repos"]["ABC"]["code"] = json!("DEF");
    refusal_position(&write_json(dir.path(), &repo)?)?;
    let mut workspace = sample_json(dir.path())?;
    workspace["workspaces"]["GRP"]["key"] = json!("OTHER");
    refusal_position(&write_json(dir.path(), &workspace)?)?;
    Ok(())
}

#[test]
fn registry_file_refuses_a_workspace_breaking_its_members_or_title() -> TestResult {
    let dir = tempfile::tempdir()?;
    let breaks = [
        ("members", json!([])),
        ("members", json!(["DEF", "ABC"])),
        ("members", json!(["ABC", "ABC"])),
        ("members", json!(["abc"])),
        ("title", json!("t".repeat(73))),
    ];
    for (field, value) in breaks {
        let mut registry = sample_json(dir.path())?;
        registry["workspaces"]["GRP"][field] = value.clone();
        let path = write_json(dir.path(), &registry)?;
        assert!(
            refusal_position(&path).is_ok(),
            "{field} = {value} was accepted"
        );
    }
    let mut longest = sample_json(dir.path())?;
    longest["workspaces"]["GRP"]["title"] = json!("\u{e9}".repeat(72));
    Registry::read(&write_json(dir.path(), &longest)?)?;
    Ok(())
}

#[test]
fn registry_file_refuses_a_malformed_repo_id() -> TestResult {
    let dir = tempfile::tempdir()?;
    for repo_id in ["0123456789abcde", "0123456789abcdef0", "0123456789ABCDEF"] {
        assert!(repo_id.parse::<RepoId>().is_err(), "{repo_id}");
        let mut value = sample_json(dir.path())?;
        value["repos"]["ABC"]["repo_id"] = json!(repo_id);
        refusal_position(&write_json(dir.path(), &value)?)?;
    }
    Ok(())
}

#[test]
fn registry_file_write_replaces_the_file_whole_and_leaves_no_temporary_file() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("registry.json");
    let full = sample(dir.path())?;
    full.write(&path)?;
    let mut smaller = full.clone();
    smaller.repos.remove("DEF");
    smaller.write(&path)?;
    assert_eq!(Registry::read(&path)?, smaller);
    assert_eq!(names(dir.path())?, ["registry.json"]);
    Ok(())
}

#[test]
fn registry_file_write_creates_the_missing_hub_home() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("hub").join("registry.json");
    Registry::default().write(&path)?;
    assert_eq!(Registry::read(&path)?, Registry::default());
    Ok(())
}

#[test]
fn registry_file_failed_write_keeps_the_old_file_and_no_temporary_file() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("registry.json");
    let registry = sample(dir.path())?;
    registry.write(&path)?;
    let before = fs::read(&path)?;
    // A folder where the file's own name is renamed over fails the rename
    // on every platform, after the temporary file is written.
    let blocked = dir.path().join("blocked");
    fs::create_dir_all(blocked.join("registry.json").join("inner"))?;
    let refused = registry.write(&blocked.join("registry.json"));
    assert!(
        matches!(refused, Err(RegistryError::Io { .. })),
        "{refused:?}"
    );
    assert_eq!(names(&blocked)?, ["registry.json"]);
    assert_eq!(fs::read(&path)?, before);
    Ok(())
}
