//! A sibling build after the workspace test build: it finds the binary
//! that build linked and leaves it in place, also when a dev-dependency
//! turns on a feature of one of the binary's dependencies.
#![cfg(unix)]

use std::error::Error;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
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
    let linked = linked_artifact(&folder, &app)?;
    let inode = fs::metadata(&linked)?.ino();

    let built = eawf_testkit::binary::build_in(&root, "app", &folder)?;

    assert_eq!(built, app);
    assert_eq!(
        fs::metadata(&linked)?.ino(),
        inode,
        "the sibling build re-linked the binary the test build linked"
    );
    assert!(
        fs::read(&app)? == fs::read(&linked)?,
        "the binary in place is not the one the test build linked"
    );
    Ok(())
}

/// Returns the file below `folder` that the linker wrote and Cargo put in
/// place as `app`, found by its bytes, so the search holds for any layout
/// of Cargo's build folder. Cargo hard-links it into place on Linux but
/// copies it on macOS, anew on every build, so there the binary in place
/// keeps no inode: the linker's own output does.
fn linked_artifact(folder: &Path, app: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let bytes = fs::read(app)?;
    let mut folders = vec![folder.to_path_buf()];
    while let Some(dir) = folders.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                folders.push(path);
            } else if kind.is_file()
                && path != app
                && entry.metadata()?.len() == bytes.len() as u64
                && fs::read(&path)? == bytes
            {
                return Ok(path);
            }
        }
    }
    Err(format!(
        "no file below {} holds the bytes of {}",
        folder.display(),
        app.display()
    )
    .into())
}
