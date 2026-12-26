//! Putting a finished file in the place of another, in a folder a jailed
//! process may write, where that process may have put anything there.

use std::fs;
use std::io;
use std::path::Path;

/// Renames the file `staged` to `path` in the same folder, in place of what
/// stands there: a link, a Windows junction among them, or a named pipe is
/// replaced and neither followed nor opened. Who reads `path` finds the
/// earlier file or the new one, whole; only a link to a folder on Windows is
/// removed before the rename.
///
/// # Errors
///
/// Returns the system's error when `staged` is missing or `path` is a folder.
pub fn put_in_place(staged: &Path, path: &Path) -> io::Result<()> {
    let renamed = fs::rename(staged, path);
    // Windows renames no file over a link to a folder.
    #[cfg(windows)]
    if renamed.is_err() && fs::symlink_metadata(path).is_ok_and(|found| found.is_symlink()) {
        fs::remove_dir(path)?;
        return fs::rename(staged, path);
    }
    renamed
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::put_in_place;

    type TestResult = Result<(), Box<dyn Error>>;

    /// A folder with the file `staged` and the folder `target`, which holds
    /// the file `kept`; removed on drop.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> std::io::Result<Self> {
            let folder = format!("eawf-replace-{name}-{}", std::process::id());
            let folder = std::env::temp_dir().join(folder);
            fs::create_dir_all(folder.join("target"))?;
            fs::write(folder.join("target").join("kept"), "kept")?;
            fs::write(folder.join("staged"), "new")?;
            Ok(Self(folder))
        }

        fn put(&self) -> std::io::Result<()> {
            put_in_place(&self.0.join("staged"), &self.0.join("file"))
        }

        /// Asserts that the new file stands in place and `target` is whole.
        fn holds_the_new_file(&self) -> TestResult {
            let file = self.0.join("file");
            assert!(fs::symlink_metadata(&file)?.is_file());
            assert_eq!(fs::read_to_string(&file)?, "new");
            assert!(!self.0.join("staged").exists());
            let kept = self.0.join("target").join("kept");
            assert_eq!(fs::read_to_string(kept)?, "kept");
            Ok(())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn link_to_folder(target: &Path, link: &Path) -> TestResult {
        Ok(std::os::unix::fs::symlink(target, link)?)
    }

    /// Makes a junction, which needs no privilege.
    #[cfg(windows)]
    fn link_to_folder(target: &Path, link: &Path) -> TestResult {
        let made = std::process::Command::new("cmd")
            .args(["/d", "/c", "mklink", "/J"])
            .args([link, target])
            .stdout(std::process::Stdio::null())
            .status()?;
        assert!(made.success(), "no junction was made");
        Ok(())
    }

    #[test]
    fn a_link_to_a_folder_is_replaced_and_not_followed() -> TestResult {
        let scratch = Scratch::new("link")?;
        link_to_folder(&scratch.0.join("target"), &scratch.0.join("file"))?;
        scratch.put()?;
        scratch.holds_the_new_file()
    }

    #[test]
    fn an_earlier_file_is_replaced() -> TestResult {
        let scratch = Scratch::new("file")?;
        fs::write(scratch.0.join("file"), "an earlier, longer text")?;
        scratch.put()?;
        scratch.holds_the_new_file()
    }

    #[test]
    fn a_folder_stays_and_a_missing_staged_file_is_refused() -> TestResult {
        let scratch = Scratch::new("folder")?;
        fs::create_dir(scratch.0.join("file"))?;
        assert!(scratch.put().is_err());
        assert!(scratch.0.join("file").is_dir());

        fs::remove_dir(scratch.0.join("file"))?;
        fs::remove_file(scratch.0.join("staged"))?;
        let missing = scratch.put().map_err(|error| error.kind());
        assert_eq!(missing, Err(std::io::ErrorKind::NotFound));
        Ok(())
    }
}
