//! The one crate that may.

fn version() -> std::io::Result<std::process::Output> {
    eawf_layout::process::command("git").arg("--version").output()
}
