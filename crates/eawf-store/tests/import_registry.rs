//! The import of a 0.7 registry over a fixture: every row lands as the
//! importer table says, the 0.7 file is never written, and a dry run
//! writes nothing.
//!
//! Each fixture repository is a scrubbed 0.7.4 tree unpacked into a
//! temporary folder; every path the registry names lies in that folder.

use std::error::Error;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::Command;

use eawf_store::import::registry::{
    DropReason, ImportError, ImportRow, RegistryImport, import_registry,
};
use eawf_store::registry::{Registry, repo_id};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn Error>>;

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/legacy");

/// The time the import runs at, which names the archive.
const NOW: &str = "2026-12-20T10:00:00Z";

/// The charter of the one Track of the F2 tree.
const F2_CHARTER: &str = "Admit and move records through the operator surface.";

/// Unpacks the fixture tree `name` (`F2` holds project PRFB, `F4` PRFD)
/// into `dir`.
fn unpack(name: &str, dir: &Path) -> TestResult {
    fs::create_dir_all(dir)?;
    let archive = File::open(Path::new(FIXTURES).join(format!("{name}.tar.gz")))?;
    tar::Archive::new(flate2::read::GzDecoder::new(archive)).unpack(dir)?;
    Ok(())
}

/// Runs git in `dir`, ignoring the machine's global and system settings.
fn git(dir: &Path, args: &[&str]) -> TestResult {
    let output = Command::new("git")
        .args(["-c", "user.name=eawf fixture", "-c", "user.email="])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", dir.join("no-global-config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("git {args:?}: {}", String::from_utf8_lossy(&output.stderr)).into())
    }
}

/// Makes `dir` a git repository with one commit.
fn git_repo(dir: &Path) -> TestResult {
    fs::create_dir_all(dir)?;
    git(dir, &["init", "--quiet", "--initial-branch=main"])?;
    git(dir, &["commit", "--quiet", "--allow-empty", "-m", "init"])
}

fn sha256(path: &Path) -> Result<Vec<u8>, Box<dyn Error>> {
    Ok(Sha256::digest(fs::read(path)?).to_vec())
}

/// The fixture: a 0.7 registry and the folders its entries name.
struct Fixture {
    dir: TempDir,
    source: PathBuf,
}

impl Fixture {
    /// Builds one entry per row of the importer table:
    ///
    /// - `PRFB`: an existing repository holding project PRFB;
    /// - `PRFD`: an existing repository holding project PRFD, alone in a
    ///   workspace of its own code;
    /// - `OTHER`: an existing repository whose generation names PRFB;
    /// - `GONE`: a path that does not exist;
    /// - `WT`: a linked worktree holding the state, its main checkout none;
    /// - `HUB`: a folder outside git, its title and charter folded into
    ///   workspace `HUB`, which also lists PRFB, OTHER and GONE.
    fn build() -> Result<Self, Box<dyn Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        for (folder, tree) in [("prfb", "F2"), ("prfd", "F4"), ("other", "F2")] {
            git_repo(&root.join(folder))?;
            unpack(tree, &root.join(folder))?;
        }
        git_repo(&root.join("server"))?;
        git(
            &root.join("server"),
            &["worktree", "add", "--quiet", "-b", "dev", "../server-dev"],
        )?;
        unpack("F4", &root.join("server-dev"))?;
        unpack("F2", &root.join("hub"))?;
        let entry = |code: &str, folder: &str, title: Value| {
            json!({
                "code": code,
                "path": root.join(folder),
                "title": title,
                "last_seen": "2026-11-21T08:00:00+00:00",
            })
        };
        let registry = json!({
            "version": "1",
            "updated_at": "2026-11-21T08:00:00+00:00",
            "active_code": "PRFB",
            "repos": {
                "GONE": entry("GONE", "gone", Value::Null),
                "HUB": entry("HUB", "hub", json!("The hub group")),
                "OTHER": entry("OTHER", "other", json!("Other")),
                "PRFB": entry("PRFB", "prfb", json!("Proof B")),
                "PRFD": entry("PRFD", "prfd", Value::Null),
                "WT": entry("WT", "server-dev", Value::Null),
            },
            "workspaces": {
                "HUB": {
                    "key": "HUB",
                    "title": "Old title",
                    "member_project_codes": ["GONE", "HUB", "OTHER", "PRFB"],
                    "home_project_code": "HUB",
                    "revision": 4,
                    "updated_at": "2026-11-21T08:00:00+00:00",
                },
                "PRFD": {
                    "key": "PRFD",
                    "title": null,
                    "member_project_codes": ["PRFD"],
                    "home_project_code": "PRFD",
                    "revision": 1,
                },
            },
        });
        let source = root.join("legacy-home").join("registry.json");
        fs::create_dir_all(source.parent().ok_or("no parent")?)?;
        fs::write(&source, serde_json::to_vec_pretty(&registry)?)?;
        Ok(Self { dir, source })
    }

    fn root(&self) -> &Path {
        self.dir.path()
    }

    fn hub_home(&self) -> PathBuf {
        self.root().join("hub-home")
    }

    /// Imports the fixture registry at [`NOW`]; the outer error is the
    /// test's own, the inner one the import's.
    fn run(&self, dry_run: bool) -> Result<Result<RegistryImport, ImportError>, Box<dyn Error>> {
        Ok(import_registry(
            &self.source,
            &self.hub_home(),
            &NOW.parse()?,
            dry_run,
        ))
    }
}

#[test]
fn import_registry_lands_every_row_per_the_importer_table() -> TestResult {
    let fixture = Fixture::build()?;
    let root = fixture.root();
    let before = sha256(&fixture.source)?;
    let import = fixture.run(false)??;
    assert_eq!(sha256(&fixture.source)?, before, "the 0.7 file changed");

    let registry = &import.registry;
    assert_eq!(
        registry.repos.keys().collect::<Vec<_>>(),
        ["PRFB", "PRFD"],
        "{:#?}",
        import.rows
    );
    let prfb = &registry.repos["PRFB"];
    let prfb_root = fs::canonicalize(root.join("prfb"))?;
    assert_eq!(prfb.code.as_str(), "PRFB");
    assert_eq!(
        prfb.main_root,
        eawf_store::Repo::without_verbatim_prefix(prfb_root.clone())
    );
    let common_dir = prfb.common_dir.as_deref().ok_or("no common dir")?;
    assert_eq!(prfb.repo_id, repo_id(common_dir)?);
    assert_eq!(prfb.repo_id, repo_id(&prfb_root.join(".git"))?);
    assert_eq!(prfb.registered_at.as_str(), NOW);
    assert_eq!(prfb.workspace.as_ref().map(|key| key.as_str()), Some("HUB"));
    assert_eq!(registry.repos["PRFD"].workspace, None);

    assert_eq!(registry.workspaces.keys().collect::<Vec<_>>(), ["HUB"]);
    let hub = &registry.workspaces["HUB"];
    assert_eq!(hub.title.as_deref(), Some("The hub group"));
    assert_eq!(hub.charter.as_deref(), Some(F2_CHARTER));
    let members: Vec<&str> = hub.members.iter().map(|code| code.as_str()).collect();
    assert_eq!(members, ["PRFB"]);

    let rows = &import.rows;
    let has = |want: &dyn Fn(&ImportRow) -> bool| rows.iter().any(want);
    assert!(has(
        &|row| matches!(row, ImportRow::Registered { code, .. } if code.as_str() == "PRFB")
    ));
    assert!(has(
        &|row| matches!(row, ImportRow::Registered { code, .. } if code.as_str() == "PRFD")
    ));
    assert!(has(
        &|row| matches!(row, ImportRow::CodeDiffers { key, code } if key == "OTHER" && code == "PRFB")
    ));
    assert!(has(
        &|row| matches!(row, ImportRow::Missing { key, .. } if key == "GONE")
    ));
    let refusal = rows
        .iter()
        .find(|row| matches!(row, ImportRow::LinkedWorktree { key, .. } if key == "WT"))
        .ok_or("no linked-worktree row")?;
    let text = refusal.to_string();
    assert!(
        text.contains("check out dev in its main checkout")
            && text.contains("start the repository fresh"),
        "{text}"
    );
    assert!(has(
        &|row| matches!(row, ImportRow::Folded { key, workspace } if key == "HUB" && workspace.as_str() == "HUB")
    ));
    assert!(has(&|row| matches!(
        row,
        ImportRow::WorkspaceDropped { key, reason: DropReason::SingleMember, .. } if key == "PRFD"
    )));
    assert!(has(&|row| matches!(
        row,
        ImportRow::WorkspaceKept { key, left_out } if key == "HUB" && left_out == &["GONE", "HUB", "OTHER"]
    )));
    assert_eq!(rows.len(), 8, "{rows:#?}");

    let written = Registry::read(&fixture.hub_home().join("registry.json"))?;
    assert_eq!(&written, registry);
    let archive = fixture
        .hub_home()
        .join("archive")
        .join("2026-12-20-registry-v1.json");
    assert_eq!(import.archive, archive);
    assert_eq!(sha256(&archive)?, before);
    Ok(())
}

#[test]
fn import_registry_dry_run_writes_nothing() -> TestResult {
    let fixture = Fixture::build()?;
    let before = sha256(&fixture.source)?;
    let dry = fixture.run(true)??;
    assert!(!fixture.hub_home().exists());
    assert_eq!(sha256(&fixture.source)?, before);
    let real = fixture.run(false)??;
    assert_eq!(dry.rows, real.rows);
    assert_eq!(dry.registry, real.registry);
    Ok(())
}

#[test]
fn import_registry_run_again_keeps_the_first_registration() -> TestResult {
    let fixture = Fixture::build()?;
    let first = fixture.run(false)??;
    let again = import_registry(
        &fixture.source,
        &fixture.hub_home(),
        &"2026-12-21T10:00:00Z".parse()?,
        false,
    )?;
    assert_eq!(again.registry, first.registry);
    for code in ["PRFB", "PRFD"] {
        assert!(again.rows.iter().any(
            |row| matches!(row, ImportRow::AlreadyRegistered { code: found } if found.as_str() == code)
        ));
    }
    Ok(())
}

#[test]
fn import_registry_refuses_a_code_registered_at_another_repository() -> TestResult {
    let fixture = Fixture::build()?;
    let first = fixture.run(false)??;
    let moved = fixture.root().join("prfb-clone");
    git_repo(&moved)?;
    unpack("F2", &moved)?;
    let mut source: Value = serde_json::from_slice(&fs::read(&fixture.source)?)?;
    source["repos"]["PRFB"]["path"] = json!(moved);
    fs::write(&fixture.source, serde_json::to_vec(&source)?)?;
    let again = fixture.run(false)??;
    assert_eq!(again.registry, first.registry);
    assert!(
        again
            .rows
            .iter()
            .any(|row| matches!(row, ImportRow::CodeTaken { code, .. } if code.as_str() == "PRFB"))
    );
    Ok(())
}

#[test]
fn import_registry_reports_an_entry_that_is_not_a_legacy_tree() -> TestResult {
    let fixture = Fixture::build()?;
    let bare = fixture.root().join("plain");
    git_repo(&bare)?;
    let mut source: Value = serde_json::from_slice(&fs::read(&fixture.source)?)?;
    source["repos"]["PLAIN"] = json!({"code": "PLAIN", "path": bare});
    fs::write(&fixture.source, serde_json::to_vec(&source)?)?;
    let import = fixture.run(true)??;
    assert!(
        import
            .rows
            .iter()
            .any(|row| matches!(row, ImportRow::NotImported { key, .. } if key == "PLAIN"))
    );
    assert!(!import.registry.repos.contains_key("PLAIN"));
    Ok(())
}

#[test]
fn import_registry_refuses_a_source_breaking_the_closed_model() -> TestResult {
    let fixture = Fixture::build()?;
    let mut source: Value = serde_json::from_slice(&fs::read(&fixture.source)?)?;
    source["repos"]["PRFB"]["extra"] = json!(true);
    fs::write(&fixture.source, serde_json::to_vec_pretty(&source)?)?;
    let refused = fixture.run(true)?;
    assert!(
        matches!(refused, Err(ImportError::Source { line, column, .. }) if line > 0 && column > 0),
        "{refused:?}"
    );
    fs::remove_file(&fixture.source)?;
    let missing = fixture.run(true)?;
    assert!(
        matches!(missing, Err(ImportError::Io { .. })),
        "{missing:?}"
    );
    Ok(())
}
