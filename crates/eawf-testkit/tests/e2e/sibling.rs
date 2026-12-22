//! A sibling build after the workspace test build: it finds the binary
//! that build linked and leaves it in place, also when a dev-dependency
//! turns on a feature of one of the binary's dependencies.
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::process::Stdio;

type TestResult = Result<(), Box<dyn Error>>;

/// A workspace whose `app` binary depends on `flag`, while `user` turns on
/// `flag`'s feature `on` through a dev-dependency only; `app` has an
/// integration test, so the test build links the `app` binary.
const FILES: [(&str, &str); 8] = [
    (
        "Cargo.toml",
        "[workspace]\nresolver = \"3\"\nmembers = [\"app\", \"flag\", \"user\"]\n",
    ),
    (
        "flag/Cargo.toml",
        "[package]\nname = \"flag\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[features]\non = []\n",
    ),
    (
        "flag/src/lib.rs",
        "pub const ON: bool = cfg!(feature = \"on\");\n",
    ),
    (
        "app/Cargo.toml",
        "[package]\nname = \"app\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dependencies]\nflag = { path = \"../flag\" }\n",
    ),
    (
        "app/src/main.rs",
        "fn main() {\n    println!(\"{}\", flag::ON);\n}\n",
    ),
    (
        "app/tests/runs.rs",
        "#[test]\nfn runs() {\n    assert!(!env!(\"CARGO_BIN_EXE_app\").is_empty());\n}\n",
    ),
    (
        "user/Cargo.toml",
        "[package]\nname = \"user\"\nversion = \"0.0.0\"\nedition = \"2024\"\npublish = false\n\n[dev-dependencies]\nflag = { path = \"../flag\", features = [\"on\"] }\n",
    ),
    ("user/src/lib.rs", ""),
];

#[test]
fn sibling_build_after_the_workspace_test_build_leaves_its_binary_in_place() -> TestResult {
    let dir = tempfile::tempdir()?;
    let root = fs::canonicalize(dir.path())?;
    for (path, text) in FILES {
        let path = root.join(path);
        fs::create_dir_all(path.parent().ok_or("a fixture file has a folder")?)?;
        fs::write(path, text)?;
    }
    let target = root.join("target");
    let cargo = std::env::var_os("CARGO").ok_or("no CARGO")?;
    let status = eawf_layout::process::command(&cargo)
        .args(["test", "--no-run", "--workspace", "--quiet", "--target-dir"])
        .arg(&target)
        .current_dir(&root)
        .stdin(Stdio::null())
        .status()?;
    assert!(status.success(), "the workspace test build exited {status}");
    let folder = target.join("debug");
    let app = folder.join("app");
    let linked = fs::metadata(&app)?.ino();

    let built = eawf_testkit::binary::build_in(&root, "app", &folder)?;

    assert_eq!(built, app);
    assert_eq!(
        fs::metadata(Path::new(&app))?.ino(),
        linked,
        "the sibling build re-linked the binary the test build linked"
    );
    Ok(())
}
