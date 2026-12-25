//! The first call recovery made on a worktree, neither bounded nor closed.

use std::path::Path;

fn git(dir: &Path, args: &[&str]) -> std::io::Result<Vec<u8>> {
    let output = eawf_layout::process::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?;
    Ok(output.stdout)
}
