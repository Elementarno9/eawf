//! The call recovery made on a worktree, bounded but with filters on.

use std::path::Path;
use std::time::Duration;

fn git(dir: &Path, args: &[&str], limit: Duration) -> Result<Vec<u8>, String> {
    let output = eawf_git::within(dir, args, limit).map_err(|error| error.to_string())?;
    Ok(output.stdout)
}
