//! git under a name.

const PROGRAM: &str = "git";

fn version() -> std::io::Result<std::process::Output> {
    eawf_layout::process::command(PROGRAM).arg("--version").output()
}
