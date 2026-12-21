//! The git program, as the import runs it: every call goes through here,
//! with stdin closed, so no call waits on a prompt.

use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;

use eawf_layout::process::command;

use super::run::ImportError;

/// What one git call gave back.
pub(crate) struct Output {
    /// The exit status; `None` when a signal ended git.
    pub(crate) status: Option<i32>,
    /// Its standard output, decoded lossily.
    pub(crate) stdout: String,
    /// Its standard error, decoded lossily.
    pub(crate) stderr: String,
}

/// Runs `git -C <root> <args>` and returns what it gave back, whatever its
/// status.
///
/// # Errors
///
/// [`ImportError::Internal`] when git cannot be started.
pub(crate) fn run<I, S>(root: &Path, args: I) -> Result<Output, ImportError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let output = command("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| ImportError::Internal {
            detail: format!("cannot run git: {error}"),
        })?;
    Ok(Output {
        status: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Runs `git -C <root> <args>` and returns its standard output.
///
/// # Errors
///
/// [`ImportError::Internal`] when git cannot be started or exits other
/// than 0, naming the call and git's own message.
pub(crate) fn checked<I, S>(root: &Path, args: I) -> Result<String, ImportError>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let args: Vec<S> = args.into_iter().collect();
    let output = run(root, &args)?;
    if output.status == Some(0) {
        return Ok(output.stdout);
    }
    let call: Vec<String> = args
        .iter()
        .map(|arg| arg.as_ref().to_string_lossy().into_owned())
        .collect();
    Err(ImportError::Internal {
        detail: format!(
            "git {} in {} failed with {:?}: {}",
            call.join(" "),
            root.display(),
            output.status,
            output.stderr.trim()
        ),
    })
}

/// Splits the output of a `-z` call into its paths.
pub(crate) fn nul_separated(stdout: &str) -> impl Iterator<Item = &str> {
    stdout.split('\0').filter(|path| !path.is_empty())
}
