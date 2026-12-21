//! The one builder of child processes. Every program eawf starts is built
//! here, so that on Windows none of them opens a console window: a hook or
//! a hub started without a console would otherwise flash one per git call.

use std::ffi::OsStr;
use std::process::Command;

/// `CREATE_NO_WINDOW`: the child runs without a console window of its own.
/// Its standard streams still work when the caller redirects them.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Returns a command that runs `program`, set up to open no console window
/// on Windows; elsewhere it is [`Command::new`] unchanged.
///
/// `program` is a program name looked up on `PATH`, or a path to one, as
/// [`Command::new`] takes it. The caller adds arguments, streams and the
/// working folder as usual.
#[must_use]
pub fn command(program: impl AsRef<OsStr>) -> Command {
    // The one place a child process is created; the xtask scan refuses the
    // call anywhere else.
    #[cfg_attr(not(windows), expect(unused_mut, reason = "set on Windows only"))]
    let mut command = Command::new(program);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::process::Stdio;

    use super::command;

    #[test]
    fn command_runs_the_program_it_names() -> io::Result<()> {
        let built = command("git");
        assert_eq!(built.get_program(), "git");
        assert_eq!(built.get_args().count(), 0);
        let status = command("git")
            .arg("--version")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()?;
        assert!(status.success());
        Ok(())
    }

    #[test]
    fn command_of_an_empty_program_fails_to_spawn() {
        let spawned = command("").stdin(Stdio::null()).status();
        assert!(
            spawned.is_err(),
            "an empty program name started: {spawned:?}"
        );
    }
}
