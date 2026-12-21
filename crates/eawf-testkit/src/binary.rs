//! The `eawfd` binary a test or a perf probe runs.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use serde_json::Value;

/// The variable naming the release folder that holds the shipped binaries
/// when `cargo xtask perf` runs a probe.
const PERF_BIN_DIR_VAR: &str = "EAWF_PERF_BIN_DIR";

/// Returns the path of the `eawfd` binary to run, first match wins:
///
/// 1. `eawfd` in the folder `EAWF_PERF_BIN_DIR` names, as `cargo xtask
///    perf` sets it for a probe;
/// 2. `CARGO_BIN_EXE_eawfd`, which Cargo and nextest give the tests of
///    `eawf-hub`;
/// 3. a build of it: `$CARGO build --locked -p eawf-hub --bin eawfd`,
///    run once per process in this workspace, so a test of any other crate
///    runs the current code from a fresh target folder. The path comes
///    from Cargo's own report of the build, so it lies in whatever target
///    folder Cargo uses (`CARGO_TARGET_DIR` included).
///
/// # Errors
///
/// Returns `NotFound` when `EAWF_PERF_BIN_DIR` holds no `eawfd`, and the
/// error of the build when Cargo cannot be started, the build fails or
/// Cargo reports no `eawfd` executable; a failed build is not retried in
/// the same process.
pub fn eawfd() -> io::Result<PathBuf> {
    let name = format!("eawfd{}", std::env::consts::EXE_SUFFIX);
    if let Some(dir) = std::env::var_os(PERF_BIN_DIR_VAR) {
        let path = Path::new(&dir).join(&name);
        if !path.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("{PERF_BIN_DIR_VAR} holds no {name}: {}", path.display()),
            ));
        }
        return Ok(path);
    }
    if let Some(path) = std::env::var_os("CARGO_BIN_EXE_eawfd") {
        return Ok(PathBuf::from(path));
    }
    static BUILT: OnceLock<Result<PathBuf, String>> = OnceLock::new();
    BUILT.get_or_init(build).clone().map_err(io::Error::other)
}

/// Builds `eawfd` with the Cargo that runs this process and returns the
/// executable Cargo reports, or why there is none.
fn build() -> Result<PathBuf, String> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let output = eawf_layout::process::command(&cargo)
        .args([
            "build",
            "--locked",
            "-p",
            "eawf-hub",
            "--bin",
            "eawfd",
            "--message-format=json",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .map_err(|error| format!("cannot start {}: {error}", cargo.to_string_lossy()))?;
    if !output.status.success() {
        return Err(format!("building eawfd exited with {}", output.status));
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|message| {
            message["reason"] == "compiler-artifact" && message["target"]["name"] == "eawfd"
        })
        .find_map(|message| message["executable"].as_str().map(PathBuf::from))
        .ok_or_else(|| "cargo built no eawfd executable".to_owned())
}
