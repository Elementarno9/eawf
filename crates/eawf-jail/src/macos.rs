//! The seatbelt back end on macOS. Rendering the profile is plain code that
//! builds and is tested on every platform; only applying it with
//! `sandbox-exec` is macOS code.

/// Starts `command` under `sandbox-exec` with the Run's seatbelt profile.
///
/// # Errors
///
/// Returns [`crate::LaunchError::JailUnavailable`]: the seatbelt jail is
/// not built yet, so no process starts.
#[cfg(target_os = "macos")]
pub fn launch(_command: &std::process::Command) -> Result<std::process::Child, crate::LaunchError> {
    Err(crate::LaunchError::JailUnavailable {
        backend: crate::Backend::Seatbelt,
        reason: "the seatbelt jail is not built in this release".to_owned(),
    })
}
