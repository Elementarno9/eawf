//! The hub's side of the jail boundary: judging requests to cross it,
//! recording each decision, the reviewer and committing a Run's changes.

pub mod commit;
pub mod judge;
pub mod record;
pub mod review;

#[cfg(target_os = "linux")]
use std::path::Path;

#[cfg(target_os = "linux")]
use eawf_jail::{Backend, Confinement, LaunchError};

/// Checks that a Run confined as `confinement` can start its jail: under
/// [`Confinement::Jail`], the bubblewrap program `bwrap` is installed. A
/// Run is checked before its worktree is made and before any process
/// starts, as the launcher would otherwise start without its back end.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`] when `bwrap` is not a file.
#[cfg(target_os = "linux")]
pub fn backend_ready(confinement: Confinement, bwrap: &Path) -> Result<(), LaunchError> {
    if confinement != Confinement::Jail || bwrap.is_file() {
        return Ok(());
    }
    Err(LaunchError::JailUnavailable {
        backend: Backend::Bwrap,
        reason: format!("{} is not installed", bwrap.display()),
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use eawf_jail::{Backend, Confinement, LaunchError};

    use super::backend_ready;

    #[test]
    fn backend_ready_refuses_a_jailed_run_without_bwrap() {
        let root = tempfile::tempdir().unwrap();
        let absent = root.path().join("bwrap");
        let refused = backend_ready(Confinement::Jail, &absent);
        assert!(
            matches!(
                refused,
                Err(LaunchError::JailUnavailable {
                    backend: Backend::Bwrap,
                    ..
                })
            ),
            "{refused:?}"
        );
        assert!(backend_ready(Confinement::Off, &absent).is_ok());
        let present = root.path().join("present");
        std::fs::write(&present, "").unwrap();
        assert!(backend_ready(Confinement::Jail, &present).is_ok());
        assert!(backend_ready(Confinement::Jail, root.path()).is_err());
    }
}
