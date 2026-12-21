//! Clean: production code uses the builder; `Command::new` in this comment
//! and in the test module below does not count.

/// Runs git through the builder, never `std::process::Command::new`.
pub fn version() -> std::io::Result<std::process::ExitStatus> {
    eawf_layout::process::command("git").arg("--version").status()
}

#[cfg(test)]
mod tests {
    #[test]
    fn git_runs() {
        let status = std::process::Command::new("git").arg("--version").status();
        assert!(status.is_ok());
    }
}
