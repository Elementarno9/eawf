//! Appending in a folder another process may write: lines add up in a plain
//! file, and nothing is written through a link or to anything else.

use std::error::Error;
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use eawf_platform::append::append_only_file;

type TestResult = Result<(), Box<dyn Error>>;

/// The name of the file each test appends to.
const NAME: &str = "lines";

/// A folder below Cargo's per-target temporary folder, removed on drop.
struct Scratch(PathBuf);

impl Scratch {
    /// A scratch folder holding the folder `tmp` and the file `target`.
    fn new(name: &str) -> std::io::Result<Self> {
        let path = Path::new(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("append-{name}-{}", std::process::id()));
        if path.exists() {
            fs::remove_dir_all(&path)?;
        }
        fs::create_dir_all(path.join("tmp"))?;
        fs::write(path.join("target"), "kept\n")?;
        Ok(Self(path))
    }

    fn tmp(&self) -> PathBuf {
        self.0.join("tmp")
    }

    fn target(&self) -> PathBuf {
        self.0.join("target")
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn append_only_file_creates_the_file_then_adds_to_it() -> TestResult {
    let scratch = Scratch::new("adds")?;
    for line in ["one\n", "two\n"] {
        append_only_file(&scratch.tmp().join(NAME))?.write_all(line.as_bytes())?;
    }
    let file = scratch.tmp().join(NAME);
    assert_eq!(fs::read_to_string(&file)?, "one\ntwo\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;

        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
    }
    Ok(())
}

#[test]
fn append_only_file_refuses_a_file_with_another_link() -> TestResult {
    let scratch = Scratch::new("hard-link")?;
    fs::hard_link(scratch.target(), scratch.tmp().join(NAME))?;

    let refused = append_only_file(&scratch.tmp().join(NAME)).unwrap_err();

    assert_eq!(refused.kind(), ErrorKind::InvalidInput);
    assert_eq!(fs::read_to_string(scratch.target())?, "kept\n");
    Ok(())
}

#[test]
fn append_only_file_refuses_a_folder_in_its_place_and_a_missing_folder() -> TestResult {
    let scratch = Scratch::new("folder")?;
    fs::create_dir(scratch.tmp().join(NAME))?;
    assert!(append_only_file(&scratch.tmp().join(NAME)).is_err());

    let missing = append_only_file(&scratch.0.join("missing").join(NAME)).unwrap_err();
    assert_eq!(missing.kind(), ErrorKind::NotFound);
    assert!(!scratch.0.join("missing").exists());
    let unnamed = append_only_file(Path::new("/")).unwrap_err();
    assert_eq!(unnamed.kind(), ErrorKind::InvalidInput);
    Ok(())
}

#[cfg(unix)]
#[test]
fn append_only_file_follows_no_symbolic_link() -> TestResult {
    use std::os::unix::fs::symlink;

    let scratch = Scratch::new("symlink")?;
    let link = scratch.tmp().join(NAME);
    let new = scratch.0.join("new");
    for target in [&scratch.target(), &new] {
        symlink(target, &link)?;
        assert!(append_only_file(&scratch.tmp().join(NAME)).is_err());
        fs::remove_file(&link)?;
    }
    assert_eq!(fs::read_to_string(scratch.target())?, "kept\n");
    assert!(!new.exists(), "a file was made through the link");

    let swapped = scratch.0.join("swapped");
    symlink(scratch.tmp(), &swapped)?;
    assert!(append_only_file(&swapped.join(NAME)).is_err());
    assert!(!link.exists(), "a file was made through the linked folder");
    Ok(())
}

#[cfg(unix)]
#[test]
fn append_only_file_refuses_a_fifo_without_waiting_for_a_reader() -> TestResult {
    let scratch = Scratch::new("fifo")?;
    let fifo = scratch.tmp().join(NAME);
    let made = std::process::Command::new("mkfifo").arg(&fifo).status()?;
    assert!(made.success(), "mkfifo: {made}");
    assert!(append_only_file(&scratch.tmp().join(NAME)).is_err());

    // With a reader the open succeeds, and the file type refuses it.
    let reader = fs::OpenOptions::new().read(true).write(true).open(&fifo)?;
    let refused = append_only_file(&scratch.tmp().join(NAME)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidInput);
    drop(reader);
    Ok(())
}

#[cfg(windows)]
#[test]
fn append_only_file_follows_no_junction() -> TestResult {
    let scratch = Scratch::new("junction")?;
    let link = scratch.tmp().join(NAME);
    let swapped = scratch.0.join("swapped");
    for junction in [&link, &swapped] {
        let made = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(junction)
            .arg(scratch.0.join("tmp"))
            .status()?;
        assert!(made.success(), "mklink: {made}");
    }

    assert!(append_only_file(&scratch.tmp().join(NAME)).is_err());

    fs::remove_dir(&link)?;
    let refused = append_only_file(&swapped.join(NAME)).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::InvalidInput);
    assert!(!link.exists(), "a file was made through the junction");
    Ok(())
}
