//! The bubblewrap back end on Linux.

use std::process::{Child, Command};

use crate::{Backend, LaunchError};

/// Starts `command` inside a bubblewrap jail.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`]: the bubblewrap jail is not
/// built yet, so no process starts.
pub fn launch(_command: &Command) -> Result<Child, LaunchError> {
    Err(LaunchError::JailUnavailable {
        backend: Backend::Bwrap,
        reason: "the bubblewrap jail is not built in this release".to_owned(),
    })
}
