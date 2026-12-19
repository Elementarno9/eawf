//! `cargo xtask release-notes`: prints the release notes of one version.
//!
//! The release workflow's `prepare` job runs it in the gated checkout and
//! passes its output to `gh release create --notes-file`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result};
use eawf_release::ReleaseVersion;
use eawf_release::notes;

/// Arguments of `cargo xtask release-notes`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// The version being released, for example `0.1.0-dev.1`.
    #[arg(long)]
    pub version: ReleaseVersion,
    /// The `release-manifest.json` of the gated files.
    #[arg(long)]
    pub manifest: PathBuf,
}

/// Runs `cargo xtask release-notes`, reading `CHANGELOG.md` from the
/// current directory and printing the notes to standard output.
///
/// # Returns
///
/// Exit status 0 when the notes are printed, and 1 when `CHANGELOG.md` has
/// no or an empty section for the version, the manifest is unreadable,
/// invalid or of another version, or a file cannot be read (the reason goes
/// to standard error and nothing is printed).
pub fn run(args: Args) -> ExitCode {
    match build(&args) {
        Ok(text) => {
            print!("{text}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("release-notes: {error:#}");
            ExitCode::from(1)
        }
    }
}

fn build(args: &Args) -> Result<String> {
    let changelog_path = Path::new("CHANGELOG.md");
    let changelog = fs::read_to_string(changelog_path)
        .with_context(|| format!("read {}", changelog_path.display()))?;
    let manifest =
        fs::read(&args.manifest).with_context(|| format!("read {}", args.manifest.display()))?;
    Ok(notes::build(&changelog, &args.version, &manifest)?)
}
