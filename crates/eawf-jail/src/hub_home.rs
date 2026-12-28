//! Where a jail that opens a folder around the hub home shows it, so the
//! back ends of Linux and macOS can close it again: it holds the saved
//! Claude token and the homes of every other Run.

use std::fs;
use std::path::{Path, PathBuf};

/// The folder of the hub home that holds one folder for each Run.
const RUNS_DIR: &str = "runs";

/// Returns every path at which the folders `read_only`, each shown at its
/// own path, show the hub home. A caller hides them and then shows again
/// what the Run needs from inside. `run_home` is the private home
/// `<hub home>/runs/<Run>/<home>`, by which the hub home is known; links are
/// resolved, so a folder that reaches it under another name counts too.
///
/// # Errors
///
/// Returns why the hub home cannot be hidden: one of `read_only` is the hub
/// home itself, one of the folders `writable`, which the Run changes, holds
/// it, or `run_home` lies in an opened folder and not in a hub home.
pub(crate) fn shown_at(
    run_home: &Path,
    read_only: &[&Path],
    writable: &[&Path],
) -> Result<Vec<PathBuf>, String> {
    let run_home = resolved(run_home);
    let hub_home = run_home
        .ancestors()
        .nth(2)
        .filter(|runs| runs.ends_with(RUNS_DIR))
        .and_then(Path::parent);
    let kept = hub_home.unwrap_or(&run_home);
    let mut shown = Vec::new();
    for folder in read_only {
        let Ok(below) = kept.strip_prefix(resolved(folder)).map(Path::to_path_buf) else {
            continue;
        };
        if hub_home.is_none() {
            return Err(format!(
                "the Run's home {} is in no hub home, and the jail opens {} around it",
                run_home.display(),
                folder.display()
            ));
        }
        if below.as_os_str().is_empty() {
            return Err(format!(
                "the Run needs {}, which is the hub home and holds the saved Claude token",
                folder.display()
            ));
        }
        let path = folder.join(below);
        if !shown.contains(&path) {
            shown.push(path);
        }
    }
    if let Some(folder) = writable
        .iter()
        .find(|folder| kept.starts_with(resolved(folder)))
    {
        return Err(format!(
            "the Run may write in {}, which holds the hub home {}",
            folder.display(),
            kept.display()
        ));
    }
    Ok(shown)
}

/// Returns the folders of `needed` that lie in one of the hidden paths
/// `shown`, which a back end shows again after it hid them.
pub(crate) fn inside<'a>(
    shown: &'a [PathBuf],
    needed: impl IntoIterator<Item = &'a Path> + 'a,
) -> impl Iterator<Item = &'a Path> + 'a {
    needed
        .into_iter()
        .filter(|folder| shown.iter().any(|hidden| folder.starts_with(hidden)))
}

/// Returns `path` with its links resolved; `path` itself when it does not
/// exist.
fn resolved(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}
