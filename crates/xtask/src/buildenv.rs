//! `cargo xtask buildenv`: prints the build environment for the shared compiler cache and per-worktree target folders.
//!
//! Every worktree on a shared machine gets its own target folder outside the
//! tree, so parallel builds never contend for one lock, while all worktrees
//! share one sccache folder, so a crate compiled in one worktree is a cache
//! hit in the next.

use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use sha2::{Digest, Sha256};

/// The compiler wrapper the environment names.
const SCCACHE: &str = "sccache";

/// Arguments of `cargo xtask buildenv`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The worktree to build in.
    #[arg(
        long,
        requires = "cache_root",
        conflicts_with = "sccache_stats",
        required_unless_present = "sccache_stats"
    )]
    worktree: Option<PathBuf>,
    /// The folder outside the worktree that holds every target folder and the shared sccache folder.
    #[arg(long, requires = "worktree")]
    cache_root: Option<PathBuf>,
    /// A file holding the output of `sccache --show-stats --stats-format json`.
    #[arg(long)]
    sccache_stats: Option<PathBuf>,
}

/// Runs `cargo xtask buildenv`.
///
/// With `--worktree` and `--cache-root`, prints one `NAME=value` line each
/// for `CARGO_TARGET_DIR` (`<cache root>/target/<worktree folder name>-<first
/// 8 hex of the sha256 of the worktree path>`), `RUSTC_WRAPPER=sccache`,
/// `SCCACHE_DIR` (`<cache root>/sccache`) and `SCCACHE_BASEDIRS` (the
/// worktree). Both folders must exist and are resolved to their canonical
/// paths first, so two spellings of one worktree get one target folder. When
/// no `sccache` lies on `PATH`, prints only `CARGO_TARGET_DIR` and a note on
/// standard error, because a wrapper that cannot start fails every build.
///
/// With `--sccache-stats`, prints `hits=<n>`, `misses=<n>` and
/// `hit_rate=<percent with two decimals>%`, or `hit_rate=n/a` when the stats
/// count no compilation.
///
/// Returns exit status 0 on success, or 2 when the cache root lies inside
/// the worktree, a folder does not exist, or the stats file cannot be read
/// or lacks the sccache stats shape; a usage error exits 2 from the argument
/// parser.
pub fn run(args: Args) -> ExitCode {
    let result = match (args.worktree, args.cache_root, args.sccache_stats) {
        (Some(worktree), Some(cache_root), None) => {
            environment(&worktree, &cache_root, env::var_os("PATH").as_deref())
        }
        (None, None, Some(stats)) => stats_report(&stats),
        // The argument parser admits only the two forms above.
        _ => unreachable!("clap enforces --worktree with --cache-root, or --sccache-stats alone"),
    };
    match result {
        Ok(lines) => {
            for line in lines {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("buildenv: {error:#}");
            ExitCode::from(2)
        }
    }
}

/// The environment lines for `worktree`, with `path_var` as the value of
/// `PATH` searched for the wrapper.
fn environment(
    worktree: &Path,
    cache_root: &Path,
    path_var: Option<&OsStr>,
) -> Result<Vec<String>> {
    let worktree = fs::canonicalize(worktree)
        .with_context(|| format!("resolve the worktree {}", worktree.display()))?;
    let cache_root = fs::canonicalize(cache_root)
        .with_context(|| format!("resolve the cache root {}", cache_root.display()))?;
    if cache_root.starts_with(&worktree) {
        bail!(
            "the cache root {} lies inside the worktree {}; choose a folder outside it",
            cache_root.display(),
            worktree.display()
        );
    }
    let Some(name) = worktree.file_name() else {
        bail!(
            "the worktree {} has no folder name to key its target folder by",
            worktree.display()
        );
    };
    let digest = Sha256::digest(worktree.as_os_str().as_encoded_bytes());
    let key: String = digest
        .iter()
        .take(4)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let target = cache_root
        .join("target")
        .join(format!("{}-{key}", name.to_string_lossy()));
    let mut lines = vec![format!("CARGO_TARGET_DIR={}", target.display())];
    if on_path(SCCACHE, path_var) {
        lines.push(format!("RUSTC_WRAPPER={SCCACHE}"));
        lines.push(format!(
            "SCCACHE_DIR={}",
            cache_root.join(SCCACHE).display()
        ));
        lines.push(format!("SCCACHE_BASEDIRS={}", worktree.display()));
    } else {
        eprintln!(
            "buildenv: no {SCCACHE} on PATH; RUSTC_WRAPPER and the SCCACHE_ variables are left unset"
        );
    }
    Ok(lines)
}

/// Whether a file named `program` (with the platform's executable suffix)
/// lies in a folder of `path_var`.
fn on_path(program: &str, path_var: Option<&OsStr>) -> bool {
    let file = format!("{program}{}", env::consts::EXE_SUFFIX);
    path_var.is_some_and(|value| env::split_paths(value).any(|folder| folder.join(&file).is_file()))
}

/// The hits, misses and hit rate lines of the sccache stats in `path`.
fn stats_report(path: &Path) -> Result<Vec<String>> {
    let source = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    // The stats are a foreign format with many fields that vary by sccache
    // version, so only the two counters read here are required.
    let stats: Value =
        serde_json::from_str(&source).with_context(|| format!("parse {}", path.display()))?;
    let hits = counter_total(&stats, "cache_hits")
        .with_context(|| format!("read the hits of {}", path.display()))?;
    let misses = counter_total(&stats, "cache_misses")
        .with_context(|| format!("read the misses of {}", path.display()))?;
    let rate = if hits == 0 && misses == 0 {
        "n/a".to_owned()
    } else {
        // Counts stay far below 2^52, so the float division is exact enough
        // for two decimals.
        let total = hits as f64 + misses as f64;
        format!("{:.2}%", hits as f64 / total * 100.0)
    };
    Ok(vec![
        format!("hits={hits}"),
        format!("misses={misses}"),
        format!("hit_rate={rate}"),
    ])
}

/// The sum over every language of the counter `stats.<name>.counts`.
fn counter_total(stats: &Value, name: &str) -> Result<u64> {
    let pointer = format!("/stats/{name}/counts");
    let Some(counts) = stats.pointer(&pointer).and_then(Value::as_object) else {
        bail!("no object at {pointer}");
    };
    let mut total: u64 = 0;
    for (language, count) in counts {
        let Some(count) = count.as_u64() else {
            bail!("{pointer}/{language} is not a count");
        };
        let Some(sum) = total.checked_add(count) else {
            bail!("{pointer} overflows");
        };
        total = sum;
    }
    Ok(total)
}
