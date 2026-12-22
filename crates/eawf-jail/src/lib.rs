//! The `JailPolicy` compiler with its bubblewrap, seatbelt and Windows back
//! ends, and the egress proxy.

pub mod activity;
pub mod contract;
pub mod credential;
pub mod env;
#[cfg(target_os = "linux")]
pub mod linux;
pub mod macos;
pub mod policy;
pub mod provider;
pub mod proxy;
pub mod refusal;
pub mod windows;

use std::process::{Child, Command};

use serde::Serialize;

/// The mechanism that confines a worker Run, one per operating system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    /// bubblewrap from the distribution package, on Linux.
    Bwrap,
    /// `sandbox-exec` with a generated seatbelt profile, on macOS.
    Seatbelt,
    /// An MXC ProcessContainer, on Windows.
    Mxc,
}

#[cfg(target_os = "linux")]
const HOST: Backend = Backend::Bwrap;
#[cfg(target_os = "macos")]
const HOST: Backend = Backend::Seatbelt;
#[cfg(windows)]
const HOST: Backend = Backend::Mxc;

impl Backend {
    /// Returns the back end of the operating system this build targets.
    #[must_use]
    pub const fn for_host() -> Self {
        HOST
    }
}

/// Why a worker Run's jail did not start.
#[derive(Debug, thiserror::Error)]
pub enum LaunchError {
    /// The jail cannot start on this host, so no process started.
    #[error("jail_unavailable: {reason}")]
    JailUnavailable {
        /// The back end that refused.
        backend: Backend,
        /// What failed, in the words of the failing doctor check.
        reason: String,
    },
}

/// Starts `command` inside the jail of this host's back end.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`] when the jail cannot start; no
/// process starts then.
pub fn launch(command: &Command) -> Result<Child, LaunchError> {
    #[cfg(target_os = "linux")]
    use crate::linux as host;
    #[cfg(target_os = "macos")]
    use crate::macos as host;
    #[cfg(windows)]
    use crate::windows::spawn as host;
    host::launch(command)
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::{Backend, LaunchError, launch};

    #[test]
    fn backend_for_host_serialises_as_its_mechanism_name() -> Result<(), serde_json::Error> {
        let names = [
            (Backend::Bwrap, "\"bwrap\""),
            (Backend::Seatbelt, "\"seatbelt\""),
            (Backend::Mxc, "\"mxc\""),
        ];
        for (backend, name) in names {
            assert_eq!(serde_json::to_string(&backend)?, name);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn backend_for_host_is_bwrap_on_linux() {
        assert_eq!(Backend::for_host(), Backend::Bwrap);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn backend_for_host_is_seatbelt_on_macos() {
        assert_eq!(Backend::for_host(), Backend::Seatbelt);
    }

    #[cfg(windows)]
    #[test]
    fn backend_for_host_is_mxc_on_windows() {
        assert_eq!(Backend::for_host(), Backend::Mxc);
    }

    #[test]
    fn backend_for_host_launch_refuses_with_jail_unavailable() {
        let refused = launch(&Command::new("true"));
        assert!(
            matches!(
                refused,
                Err(LaunchError::JailUnavailable { backend, .. }) if backend == Backend::for_host()
            ),
            "{refused:?}"
        );
    }
}
