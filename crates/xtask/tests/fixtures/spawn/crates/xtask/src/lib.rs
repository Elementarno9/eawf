//! Outside the scanned crates: a direct call here is not reported.

pub fn version() -> std::io::Result<std::process::ExitStatus> {
    std::process::Command::new("git").arg("--version").status()
}
