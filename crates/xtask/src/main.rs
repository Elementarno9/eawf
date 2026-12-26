//! `cargo xtask`: parses the verb and hands it to its module. An unknown
//! verb is a usage error and exits 2.

mod dist;
mod npm;
mod release_notes;

use std::process::ExitCode;

use clap::{Parser, Subcommand};
use xtask::{
    affected, buildenv, codex_types, deps, ledger, perf, quarantine, release_facts, scan, size,
};

/// Repository tasks, run as `cargo xtask <verb>`.
#[derive(Debug, Parser)]
#[command(name = "xtask")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Select the crates and tests a change affects.
    Affected(affected::Args),
    /// Filter quarantined tests out of a nextest run.
    Quarantine(quarantine::Args),
    /// Check commit identities and scan the tree for leaks.
    Scan(scan::Args),
    /// Check that each new direct dependency names its owner, repository and reason.
    Deps(deps::Args),
    /// Check the proof ledger rows.
    Ledger(ledger::Args),
    /// Measure the performance checks and the build-time budgets.
    Perf(perf::Args),
    /// Report the line count of each crate.
    Size(size::Args),
    /// Print the build environment for the shared compiler cache and per-worktree target folders.
    Buildenv(buildenv::Args),
    /// Compute the release preflight facts of one commit.
    ReleaseFacts(release_facts::Args),
    /// Stage the npm main package and the four platform packages from the release binaries.
    NpmStage(npm::Args),
    /// Write release-manifest.json over the assembled dist folder.
    DistManifest(dist::ManifestArgs),
    /// Print the release notes of one version from CHANGELOG.md and its release manifest.
    ReleaseNotes(release_notes::Args),
    /// Generate the hub's Codex app-server types from the committed schema.
    CodexTypes(codex_types::Args),
}

fn main() -> ExitCode {
    match Cli::parse().command {
        Command::Affected(args) => affected::run(args),
        Command::Quarantine(args) => quarantine::run(args),
        Command::Scan(args) => scan::run(args),
        Command::Deps(args) => deps::run(args),
        Command::Ledger(args) => ledger::run(args),
        Command::Perf(args) => perf::run(args),
        Command::Size(args) => size::run(args),
        Command::Buildenv(args) => buildenv::run(args),
        Command::ReleaseFacts(args) => release_facts::run(args),
        Command::NpmStage(args) => npm::run(args),
        Command::DistManifest(args) => dist::run_manifest(args),
        Command::ReleaseNotes(args) => release_notes::run(args),
        Command::CodexTypes(args) => codex_types::run(args),
    }
}
