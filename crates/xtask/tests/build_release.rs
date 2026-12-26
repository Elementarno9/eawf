//! The `build-release` recipe the gate's dist build runs: the binaries it
//! builds compile in instance `default`, which `EAWF_BUILD_INSTANCE` names
//! at build time; without it they compile in `dev`.
//!
//! One test reads the recipe from the justfile; the other runs it through
//! the real just with a stand-in cargo ahead of PATH that records what it
//! was given, so it sees the environment cargo gets. The second runs on
//! Linux only: the stand-in is a shell script.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

/// The body lines of the justfile recipe `name`, trimmed.
fn recipe(name: &str) -> Result<Vec<String>> {
    let text = fs::read_to_string(workspace_root()?.join("justfile"))?;
    let mut lines = text.lines().skip_while(|line| {
        line.split([' ', ':'])
            .next()
            .is_none_or(|head| head != name || line.starts_with(' '))
    });
    lines
        .next()
        .with_context(|| format!("the justfile defines {name}"))?;
    Ok(lines
        .map_while(|line| line.strip_prefix("    "))
        .map(|line| line.trim().to_owned())
        .collect())
}

#[test]
fn build_release_recipe_sets_instance_default_in_the_justfile() -> Result<()> {
    let body = recipe("build-release")?;
    assert_eq!(
        body.first().map(String::as_str),
        Some(
            "EAWF_BUILD_INSTANCE=default MXC_TELEMETRY_COMPONENT_PATH= cargo build --locked --release --bins --target \"$1\""
        )
    );
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn build_release_recipe_builds_in_instance_default() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;

    use anyhow::ensure;

    let scratch = tempfile::tempdir()?;
    let bin = scratch.path().join("bin");
    fs::create_dir(&bin)?;
    let record = scratch.path().join("cargo-call");
    let cargo = bin.join("cargo");
    fs::write(
        &cargo,
        format!(
            "#!/bin/sh\nprintf 'instance=%s\\nargs=%s\\n' \"${{EAWF_BUILD_INSTANCE-unset}}\" \"$*\" > '{}'\n",
            record.display()
        ),
    )?;
    fs::set_permissions(&cargo, fs::Permissions::from_mode(0o755))?;
    let path = std::env::join_paths(std::iter::once(bin.clone()).chain(std::env::split_paths(
        &std::env::var_os("PATH").unwrap_or_default(),
    )))?;

    let output = Command::new("just")
        .arg("--justfile")
        .arg(workspace_root()?.join("justfile"))
        .args(["build-release", "x86_64-unknown-linux-gnu"])
        .env("PATH", path)
        .env_remove("EAWF_BUILD_INSTANCE")
        .output()
        .context("run just; the recipes need it installed")?;
    ensure!(
        output.status.success(),
        "just build-release exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        fs::read_to_string(&record)?,
        "instance=default\n\
         args=build --locked --release --bins --target x86_64-unknown-linux-gnu\n"
    );
    Ok(())
}
