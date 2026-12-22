//! Spawning a Run's MXC container with live stdio pipes.

use std::process::{Child, Command};

use crate::{Backend, LaunchError};

/// Starts `command` inside an MXC ProcessContainer.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`]: the MXC jail is not built
/// yet, so no process starts.
pub fn launch(_command: &Command) -> Result<Child, LaunchError> {
    Err(LaunchError::JailUnavailable {
        backend: Backend::Mxc,
        reason: "the MXC jail is not built in this release".to_owned(),
    })
}
