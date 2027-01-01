//! The hub's side of the jail boundary: judging requests to cross it,
//! serving each Run's egress proxy, recording each decision, the reviewer,
//! checking and committing a Run's changes, and running a Task's gates.

pub mod claims;
pub mod commit;
pub mod egress;
pub mod gates;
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

/// Checks that `relay`, the program a jailed Run starts first to reach
/// its egress proxy, is installed. A Run is checked before its worker
/// starts, as a worker started without it would have no network route.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`] naming `relay` when it is not
/// a file.
#[cfg(target_os = "linux")]
pub fn relay_ready(relay: &Path) -> Result<(), LaunchError> {
    if relay.is_file() {
        return Ok(());
    }
    Err(LaunchError::JailUnavailable {
        backend: Backend::Bwrap,
        reason: format!("the jail relay {} is not installed", relay.display()),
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
