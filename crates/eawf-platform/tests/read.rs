//! Reading in a folder another process may write: only a plain file of a
//! bounded size is read, and nothing else holds the reader up.

use std::error::Error;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use eawf_platform::read::regular_file;

type TestResult = Result<(), Box<dyn Error>>;

/// A folder below Cargo's per-target temporary folder, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> std::io::Result<Self> {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("read-{name}-{}", std::process::id()));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn regular_file_reads_a_file_up_to_its_limit() -> TestResult {
    let scratch = Scratch::new("limit")?;
    let file = scratch.0.join("file");
    fs::write(&file, "")?;
    assert_eq!(regular_file(&file, 0)?, b"");
    fs::write(&file, "1234")?;
    assert_eq!(regular_file(&file, 4)?, b"1234");
    assert_eq!(regular_file(&file, u64::MAX)?, b"1234");
    let refused = regular_file(&file, 3).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidInput);
    Ok(())
}

#[test]
fn regular_file_refuses_a_folder_and_names_a_missing_file() -> TestResult {
    let scratch = Scratch::new("folder")?;
    let folder = regular_file(&scratch.0, 8).unwrap_err();
    assert_eq!(folder.kind(), ErrorKind::InvalidInput);
    let missing = regular_file(&scratch.0.join("missing"), 8).unwrap_err();
    assert_eq!(missing.kind(), ErrorKind::NotFound);
    Ok(())
}

#[cfg(unix)]
#[test]
fn regular_file_waits_on_no_fifo_and_follows_no_link() -> TestResult {
    let scratch = Scratch::new("fifo")?;
    let fifo = scratch.0.join("fifo");
    let made = std::process::Command::new("mkfifo")
        .arg(&fifo)
        .stdin(std::process::Stdio::null())
        .status()?;
    assert!(made.success());
    let target = scratch.0.join("target");
    fs::write(&target, "kept")?;
    let link = scratch.0.join("link");
    std::os::unix::fs::symlink(&target, &link)?;
    for path in [&fifo, &link] {
        let refused = regular_file(path, 8).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::InvalidInput, "{refused}");
    }
    Ok(())
}
