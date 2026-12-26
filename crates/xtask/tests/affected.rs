//! `cargo xtask affected` on a fixture workspace: each test copies the
//! fixture into a temporary git repository, commits one change on a branch
//! and selects the crates for the diff against `main`.
//!
//! The fixture graph: `store` depends on `model`, `cli` on `store` and, for
//! its tests, on `testkit`; `hook` has no dependents. The worker tests add
//! `eawf-hub` under `testkit` and `xtask`, the crates that test `worker/`.

mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context, Result};
use common::TempRepo;

const EVERY_CRATE: &str = "cli\nhook\nmodel\nstore\ntestkit\n";

/// The fixture workspace committed on `main`, with branch `change` checked
/// out for the change under test.
struct Fixture {
    repo: TempRepo,
}

impl Fixture {
    fn new() -> Result<Self> {
        Self::build(|_| Ok(()))
    }

    /// The fixture with the crates that test the worker added on `main`:
    /// `eawf-hub`, which `testkit` depends on as in the eawf workspace, and
    /// `xtask`, with no dependents.
    fn with_worker_testers() -> Result<Self> {
        Self::build(|root| {
            for name in ["eawf-hub", "xtask"] {
                let folder = root.join("crates").join(name);
                fs::create_dir_all(folder.join("src"))?;
                fs::write(
                    folder.join("Cargo.toml"),
                    format!(
                        "[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n"
                    ),
                )?;
                fs::write(
                    folder.join("src/lib.rs"),
                    format!("//! The fixture crate {name}.\n"),
                )?;
            }
            let testkit = root.join("crates/testkit/Cargo.toml");
            let manifest = fs::read_to_string(&testkit)?;
            fs::write(
                &testkit,
                format!("{manifest}\n[dependencies]\neawf-hub = {{ path = \"../eawf-hub\" }}\n"),
            )?;
            // The new members need lock entries for `cargo metadata --locked`;
            // path-only members resolve offline.
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let status = Command::new(cargo)
                .args(["generate-lockfile", "--offline"])
                .current_dir(root)
                .status()
                .context("start cargo generate-lockfile")?;
            anyhow::ensure!(
                status.success(),
                "cargo generate-lockfile exited with {status}"
            );
            Ok(())
        })
    }

    /// Copies the fixture into a new repository, lets `extend` change the
    /// copy, commits it on `main` and checks out branch `change`.
    fn build(extend: impl FnOnce(&Path) -> Result<()>) -> Result<Self> {
        let repo = TempRepo::init()?;
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/affected");
        copy_tree(&source, repo.path())?;
        extend(repo.path())?;
        repo.git(&["add", "--all"])?;
        repo.git(&["commit", "--quiet", "--message", "fixture"])?;
        repo.git(&["switch", "--quiet", "--create", "change"])?;
        Ok(Self { repo })
    }

    /// Writes each `(path, contents)` pair and commits them as one change.
    fn commit(&self, files: &[(&str, &str)]) -> Result<()> {
        for (path, contents) in files {
            let path = self.repo.path().join(path);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(&path, contents).with_context(|| format!("write {}", path.display()))?;
        }
        self.repo.git(&["add", "--all"])?;
        self.repo
            .git(&["commit", "--quiet", "--message", "change"])?;
        Ok(())
    }

    /// Appends a line to the file at `path` and commits it.
    fn append(&self, path: &str, line: &str) -> Result<()> {
        let current = fs::read_to_string(self.repo.path().join(path))?;
        self.commit(&[(path, &format!("{current}{line}\n"))])
    }

    /// Runs `cargo xtask affected` with `args` in the repository.
    fn affected(&self, args: &[&str]) -> Result<Output> {
        Command::new(env!("CARGO_BIN_EXE_xtask"))
            .arg("affected")
            .args(args)
            .current_dir(self.repo.path())
            .env(
                "GIT_CONFIG_GLOBAL",
                self.repo.path().join(".git/no-global-config"),
            )
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .context("start the xtask binary")
    }

    /// The standard output of a successful `affected --base main`.
    fn selection(&self) -> Result<String> {
        let output = self.affected(&["--base", "main"])?;
        anyhow::ensure!(
            output.status.success(),
            "affected exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8(output.stdout)?)
    }
}

/// Copies the folder `from` into `to`, recursively.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

#[test]
fn affected_selection_prints_only_a_changed_leaf_crate() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.append("crates/hook/src/lib.rs", "pub fn changed() {}")?;
    assert_eq!(fixture.selection()?, "hook\n");
    Ok(())
}

#[test]
fn affected_selection_adds_every_transitive_dependent_of_a_changed_model() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.append("crates/model/src/lib.rs", "pub fn changed() {}")?;
    assert_eq!(fixture.selection()?, "cli\nmodel\nstore\n");
    Ok(())
}

#[test]
fn affected_selection_adds_a_crate_that_depends_only_for_its_tests() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.append("crates/testkit/src/lib.rs", "pub fn changed() {}")?;
    assert_eq!(fixture.selection()?, "cli\ntestkit\n");
    Ok(())
}

#[test]
fn affected_selection_maps_a_manifest_change_to_its_crate() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.append("crates/store/Cargo.toml", "# changed")?;
    assert_eq!(fixture.selection()?, "cli\nstore\n");
    Ok(())
}

#[test]
fn affected_selection_selects_every_crate_for_a_lockfile_change() -> Result<()> {
    let fixture = Fixture::new()?;
    // Cargo accepts a version 3 lockfile as it is, so `--locked` still
    // resolves after this change.
    let lock = fs::read_to_string(fixture.repo.path().join("Cargo.lock"))?;
    fixture.commit(&[(
        "Cargo.lock",
        &lock.replacen("version = 4", "version = 3", 1),
    )])?;
    assert_eq!(fixture.selection()?, EVERY_CRATE);
    Ok(())
}

#[test]
fn affected_selection_selects_every_crate_for_a_root_manifest_change() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.append("Cargo.toml", "# changed")?;
    assert_eq!(fixture.selection()?, EVERY_CRATE);
    Ok(())
}

#[test]
fn affected_selection_selects_every_crate_for_a_build_configuration_change() -> Result<()> {
    let changes: [(&str, &str); 3] = [
        ("clippy.toml", "too-many-arguments-threshold = 9\n"),
        (
            "rust-toolchain.toml",
            "[toolchain]\nchannel = \"1.100.1\"\n",
        ),
        (".config/nextest.toml", "[profile.default]\nretries = 0\n"),
    ];
    for (path, contents) in changes {
        let fixture = Fixture::new()?;
        fixture.commit(&[(path, contents)])?;
        assert_eq!(fixture.selection()?, EVERY_CRATE, "a change to {path}");
    }
    Ok(())
}

#[test]
fn affected_selection_prints_nothing_for_a_state_only_change() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.commit(&[(".ea/profile.yaml", "project: FIXTURE\n")])?;
    let output = fixture.affected(&["--base", "main"])?;
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn affected_selection_prints_nothing_for_a_docs_only_change() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.commit(&[("docs/guide.md", "A guide.\n")])?;
    let output = fixture.affected(&["--base", "main"])?;
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn affected_selection_prints_nothing_for_an_empty_diff() -> Result<()> {
    let fixture = Fixture::new()?;
    let output = fixture.affected(&["--base", "main"])?;
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn affected_selection_ignores_state_paths_beside_a_crate_change() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.commit(&[
        (".ea/profile.yaml", "project: FIXTURE\n"),
        ("crates/hook/src/lib.rs", "//! Changed.\n"),
    ])?;
    assert_eq!(fixture.selection()?, "hook\n");
    Ok(())
}

#[test]
fn affected_selection_prints_nextest_package_arguments() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.append("crates/model/src/lib.rs", "pub fn changed() {}")?;
    let output = fixture.affected(&["--base", "main", "--format", "nextest"])?;
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "-p cli -p model -p store\n"
    );
    Ok(())
}

#[test]
fn affected_selection_exits_2_for_an_unknown_ref() -> Result<()> {
    let fixture = Fixture::new()?;
    let output = fixture.affected(&["--base", "no-such-ref"])?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn affected_selection_exits_2_when_cargo_metadata_fails() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.append("Cargo.toml", "[workspace")?;
    let output = fixture.affected(&["--base", "main"])?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn affected_selection_exits_2_on_a_usage_error() -> Result<()> {
    let fixture = Fixture::new()?;
    let usage_errors: [&[&str]; 2] = [&[], &["--base", "main", "--format", "json"]];
    for args in usage_errors {
        let output = fixture.affected(args)?;
        assert_eq!(output.status.code(), Some(2), "affected {args:?}");
        assert!(output.stdout.is_empty());
    }
    Ok(())
}

#[test]
fn affected_selection_maps_a_worker_change_to_its_testers_and_their_dependents() -> Result<()> {
    let fixture = Fixture::with_worker_testers()?;
    fixture.commit(&[("worker/claude/src/main.ts", "export {};\n")])?;
    assert_eq!(fixture.selection()?, "cli\neawf-hub\ntestkit\nxtask\n");
    Ok(())
}

#[test]
fn affected_selection_adds_the_worker_testers_beside_a_crate_change() -> Result<()> {
    let fixture = Fixture::with_worker_testers()?;
    fixture.commit(&[
        ("worker/claude/package-lock.json", "{}\n"),
        ("crates/hook/src/lib.rs", "//! Changed.\n"),
    ])?;
    assert_eq!(
        fixture.selection()?,
        "cli\neawf-hub\nhook\ntestkit\nxtask\n"
    );
    Ok(())
}

#[test]
fn affected_selection_prints_nothing_for_docs_beside_the_worker_testers() -> Result<()> {
    let fixture = Fixture::with_worker_testers()?;
    fixture.commit(&[("docs/worker.md", "The worker.\n")])?;
    let output = fixture.affected(&["--base", "main"])?;
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn affected_selection_ignores_a_root_path_that_only_starts_with_worker() -> Result<()> {
    let fixture = Fixture::with_worker_testers()?;
    fixture.commit(&[
        ("workers/notes.md", "Notes.\n"),
        ("worker.md", "One file.\n"),
    ])?;
    let output = fixture.affected(&["--base", "main"])?;
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn affected_selection_exits_2_when_a_worker_tester_is_no_member() -> Result<()> {
    let fixture = Fixture::new()?;
    fixture.commit(&[("worker/claude/src/main.ts", "export {};\n")])?;
    let output = fixture.affected(&["--base", "main"])?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    Ok(())
}
