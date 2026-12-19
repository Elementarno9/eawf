//! Tests of `cargo xtask buildenv`, run through the built binary with a
//! cleared environment and a fixture `PATH`, so the printed lines and the
//! exit status never depend on whether sccache is installed on the machine.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};
use tempfile::TempDir;

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/buildenv")
        .join(name)
}

/// Runs the binary with only `PATH` set, to the fixture folder `bin`.
fn xtask(bin: &str, args: &[&str]) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .env_clear()
        .env("PATH", fixture(bin))
        .args(args)
        .output()
        .context("start the xtask binary")
}

fn buildenv(bin: &str, worktree: &Path, cache_root: &Path) -> Result<Output> {
    xtask(
        bin,
        &[
            "buildenv",
            "--worktree",
            &worktree.display().to_string(),
            "--cache-root",
            &cache_root.display().to_string(),
        ],
    )
}

fn stdout_lines(output: &Output) -> Result<Vec<String>> {
    Ok(String::from_utf8(output.stdout.clone())?
        .lines()
        .map(str::to_owned)
        .collect())
}

/// A temporary folder holding the worktrees `names` and a sibling `cache`
/// folder, all canonical.
struct Layout {
    _dir: TempDir,
    cache_root: PathBuf,
    worktrees: Vec<PathBuf>,
}

fn layout(names: &[&str]) -> Result<Layout> {
    let dir = tempfile::tempdir().context("create the temporary folder")?;
    let root = fs::canonicalize(dir.path())?;
    let cache_root = root.join("cache");
    fs::create_dir(&cache_root)?;
    let mut worktrees = Vec::new();
    for name in names {
        let worktree = root.join(name);
        fs::create_dir(&worktree)?;
        worktrees.push(worktree);
    }
    Ok(Layout {
        _dir: dir,
        cache_root,
        worktrees,
    })
}

/// The pinned target folder: folder name, a dash and the first 8 hex digits
/// of the sha256 of the canonical worktree path.
fn expected_target(cache_root: &Path, worktree: &Path) -> Result<PathBuf> {
    let digest = Sha256::digest(worktree.as_os_str().as_encoded_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    let name = worktree
        .file_name()
        .context("a worktree folder name")?
        .to_string_lossy();
    Ok(cache_root
        .join("target")
        .join(format!("{name}-{}", &hex[..8])))
}

#[test]
fn buildenv_worktree_prints_the_four_pinned_variables_when_sccache_is_on_path() -> Result<()> {
    let layout = layout(&["wt-a"])?;
    let worktree = &layout.worktrees[0];
    let output = buildenv("bin-with-sccache", worktree, &layout.cache_root)?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout_lines(&output)?,
        [
            format!(
                "CARGO_TARGET_DIR={}",
                expected_target(&layout.cache_root, worktree)?.display()
            ),
            "RUSTC_WRAPPER=sccache".to_owned(),
            format!(
                "SCCACHE_DIR={}",
                layout.cache_root.join("sccache").display()
            ),
            format!("SCCACHE_BASEDIRS={}", worktree.display()),
        ]
    );
    assert!(output.stderr.is_empty(), "{output:?}");
    Ok(())
}

#[test]
fn buildenv_worktree_gives_two_worktrees_distinct_target_folders_and_one_sccache_dir() -> Result<()>
{
    let layout = layout(&["wt-a", "wt-b"])?;
    let mut runs = Vec::new();
    for worktree in &layout.worktrees {
        let output = buildenv("bin-with-sccache", worktree, &layout.cache_root)?;
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        runs.push(stdout_lines(&output)?);
    }
    let (first, second) = (&runs[0], &runs[1]);
    assert!(first[0].starts_with("CARGO_TARGET_DIR="), "{first:?}");
    assert_ne!(first[0], second[0], "target folders");
    assert_eq!(first[1..3], second[1..3], "wrapper and sccache folder");
    assert_ne!(first[3], second[3], "base folders");
    Ok(())
}

#[test]
fn buildenv_worktree_keys_two_spellings_of_one_worktree_to_one_target_folder() -> Result<()> {
    let layout = layout(&["wt-a"])?;
    let worktree = &layout.worktrees[0];
    let plain = buildenv("bin-with-sccache", worktree, &layout.cache_root)?;
    let dotted = buildenv(
        "bin-with-sccache",
        &worktree.join("."),
        &layout.cache_root.join("../cache"),
    )?;
    assert_eq!(dotted.status.code(), Some(0), "{dotted:?}");
    assert_eq!(stdout_lines(&plain)?, stdout_lines(&dotted)?);
    Ok(())
}

#[test]
fn buildenv_worktree_prints_only_the_target_folder_when_sccache_is_not_on_path() -> Result<()> {
    let layout = layout(&["wt-a"])?;
    let worktree = &layout.worktrees[0];
    let output = buildenv("bin-without-sccache", worktree, &layout.cache_root)?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout_lines(&output)?,
        [format!(
            "CARGO_TARGET_DIR={}",
            expected_target(&layout.cache_root, worktree)?.display()
        )]
    );
    assert!(
        String::from_utf8(output.stderr)?.starts_with("buildenv: no sccache on PATH"),
        "a note names the missing wrapper"
    );
    Ok(())
}

#[test]
fn buildenv_worktree_exits_2_when_the_cache_root_lies_inside_the_worktree() -> Result<()> {
    let layout = layout(&["wt-a"])?;
    let worktree = &layout.worktrees[0];
    let inside = worktree.join("target-cache");
    fs::create_dir(&inside)?;
    for cache_root in [&inside, worktree] {
        let output = buildenv("bin-with-sccache", worktree, cache_root)?;
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
        assert!(
            String::from_utf8(output.stderr)?.contains("lies inside the worktree"),
            "the refusal names the cause"
        );
    }
    Ok(())
}

#[test]
fn buildenv_worktree_exits_2_when_a_folder_does_not_exist() -> Result<()> {
    let layout = layout(&["wt-a"])?;
    let worktree = &layout.worktrees[0];
    let missing = layout.cache_root.join("missing");
    for (worktree, cache_root) in [(&missing, &layout.cache_root), (worktree, &missing)] {
        let output = buildenv("bin-with-sccache", worktree, cache_root)?;
        assert_eq!(output.status.code(), Some(2), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
    }
    Ok(())
}

#[test]
fn buildenv_worktree_is_a_usage_error_without_its_cache_root_or_beside_sccache_stats() -> Result<()>
{
    let layout = layout(&["wt-a"])?;
    let worktree = layout.worktrees[0].display().to_string();
    let cache_root = layout.cache_root.display().to_string();
    let stats = fixture("first-worktree.json").display().to_string();
    for args in [
        vec!["buildenv"],
        vec!["buildenv", "--worktree", &worktree],
        vec!["buildenv", "--cache-root", &cache_root],
        vec![
            "buildenv",
            "--worktree",
            &worktree,
            "--cache-root",
            &cache_root,
            "--sccache-stats",
            &stats,
        ],
    ] {
        let output = xtask("bin-with-sccache", &args)?;
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}: {output:?}");
    }
    Ok(())
}

fn stats(path: &Path) -> Result<Output> {
    xtask(
        "bin-without-sccache",
        &["buildenv", "--sccache-stats", &path.display().to_string()],
    )
}

/// Writes `text` as a stats file in a fresh temporary folder.
fn stats_file(text: &str) -> Result<(TempDir, PathBuf)> {
    let dir = tempfile::tempdir().context("create the temporary folder")?;
    let path = dir.path().join("stats.json");
    fs::write(&path, text).context("write the stats")?;
    Ok((dir, path))
}

#[test]
fn buildenv_sccache_stats_prints_the_figures_of_the_first_and_second_worktree_builds() -> Result<()>
{
    for (name, expected) in [
        (
            "first-worktree.json",
            ["hits=0", "misses=412", "hit_rate=0.00%"],
        ),
        (
            "second-worktree.json",
            ["hits=390", "misses=22", "hit_rate=94.66%"],
        ),
    ] {
        let output = stats(&fixture(name))?;
        assert_eq!(output.status.code(), Some(0), "{name}: {output:?}");
        assert_eq!(stdout_lines(&output)?, expected, "{name}");
    }
    Ok(())
}

#[test]
fn buildenv_sccache_stats_sums_the_counts_of_every_language() -> Result<()> {
    let (_dir, path) = stats_file(
        r#"{"stats":{"cache_hits":{"counts":{"Rust":3,"C/C++":1}},"cache_misses":{"counts":{"Rust":1}}}}"#,
    )?;
    let output = stats(&path)?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout_lines(&output)?,
        ["hits=4", "misses=1", "hit_rate=80.00%"]
    );
    Ok(())
}

#[test]
fn buildenv_sccache_stats_prints_no_rate_when_no_compilation_is_counted() -> Result<()> {
    let (_dir, path) =
        stats_file(r#"{"stats":{"cache_hits":{"counts":{}},"cache_misses":{"counts":{}}}}"#)?;
    let output = stats(&path)?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        stdout_lines(&output)?,
        ["hits=0", "misses=0", "hit_rate=n/a"]
    );
    Ok(())
}

#[test]
fn buildenv_sccache_stats_exits_2_on_a_file_without_the_stats_shape() -> Result<()> {
    for text in [
        "not json",
        r#"{"stats":{"cache_misses":{"counts":{}}}}"#,
        r#"{"stats":{"cache_hits":{"counts":{}}}}"#,
        r#"{"stats":{"cache_hits":{"counts":{"Rust":-1}},"cache_misses":{"counts":{}}}}"#,
    ] {
        let (_dir, path) = stats_file(text)?;
        let output = stats(&path)?;
        assert_eq!(output.status.code(), Some(2), "{text}: {output:?}");
        assert!(output.stdout.is_empty(), "{text}: {output:?}");
    }
    let output = stats(&fixture("missing.json"))?;
    assert_eq!(output.status.code(), Some(2), "{output:?}");
    Ok(())
}
