//! A direct call through Tokio's command, also a bypass.

pub async fn version() -> std::io::Result<std::process::ExitStatus> {
    tokio::process::Command :: new("git").arg("--version").status().await
}
