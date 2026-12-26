//! git in a test and in a comment, both allowed.

// eawf_layout::process::command("git")

#[cfg(all(test, target_os = "linux"))]
mod tests {
    fn version() -> std::io::Result<std::process::Output> {
        eawf_layout::process::command("git").arg("--version").output()
    }
}
