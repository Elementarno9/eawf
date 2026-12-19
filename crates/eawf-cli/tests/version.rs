//! `eawf --version` names the workspace version every crate inherits.

use std::process::Command;

#[test]
fn version_flag_prints_the_workspace_version() {
    let output = Command::new(env!("CARGO_BIN_EXE_eawf"))
        .arg("--version")
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert_eq!(stdout, format!("eawf {}\n", env!("CARGO_PKG_VERSION")));
}
