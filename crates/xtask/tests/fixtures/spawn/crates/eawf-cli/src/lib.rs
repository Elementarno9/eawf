//! A direct call: the bypass the scan must report.

pub fn version() -> std::io::Result<std::process::ExitStatus> {
    std::process::Command::new("git").arg("--version").status()
}
