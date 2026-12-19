//! Helpers shared by the xtask integration tests.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};
use tempfile::TempDir;

/// A git repository in a temporary folder, removed on drop. Every git call
/// ignores the user's global and system configuration, so hooks, signing
/// and identity settings of the machine never reach a fixture.
pub struct TempRepo {
    dir: TempDir,
}

impl TempRepo {
    /// Creates an empty repository on branch `main` with a local fixture
    /// identity.
    ///
    /// # Errors
    ///
    /// Returns an error when the temporary folder cannot be created or a git
    /// call fails.
    pub fn init() -> Result<Self> {
        let repo = Self {
            dir: tempfile::tempdir().context("create the temporary folder")?,
        };
        repo.git(&["init", "--quiet", "--initial-branch=main"])?;
        repo.git(&["config", "user.name", "eawf fixture"])?;
        repo.git(&["config", "user.email", ""])?;
        Ok(repo)
    }

    /// The repository's working tree.
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// Runs `git` with `args` in the working tree.
    ///
    /// # Returns
    ///
    /// The standard output of the call.
    ///
    /// # Errors
    ///
    /// Returns an error when git cannot start, exits non-zero or prints
    /// output that is not UTF-8.
    pub fn git(&self, args: &[&str]) -> Result<String> {
        let output = Command::new("git")
            .args(args)
            .current_dir(self.path())
            .env("GIT_CONFIG_GLOBAL", self.no_global_config())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .with_context(|| format!("start git {}", args.join(" ")))?;
        ensure!(
            output.status.success(),
            "git {} exited with {}: {}",
            args.join(" "),
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).context("git printed output that is not UTF-8")
    }

    /// A path that never exists, so git reads no global configuration.
    fn no_global_config(&self) -> PathBuf {
        self.dir.path().join(".git").join("no-global-config")
    }
}
