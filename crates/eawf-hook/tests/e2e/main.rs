//! Hook tests that run the built `eawf-hook` binary, and `eawfd` for the
//! cold hub, one module per test file.

mod contract;
mod guard;
mod statusline;

/// Passes `LLVM_PROFILE_FILE`, made absolute, to `command` when the test
/// runs with it, and returns `command`.
///
/// A coverage build's child spawned with a cleared environment writes its
/// profile into its working folder, which the tests require to stay
/// untouched; a relative pattern would land there as well.
///
/// # Errors
///
/// Returns the error of [`std::path::absolute`] when the test's working
/// folder cannot be read.
#[cfg(unix)]
fn coverage_profile(
    command: &mut std::process::Command,
) -> std::io::Result<&mut std::process::Command> {
    if let Some(pattern) = std::env::var_os("LLVM_PROFILE_FILE") {
        command.env("LLVM_PROFILE_FILE", std::path::absolute(pattern)?);
    }
    Ok(command)
}
