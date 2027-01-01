//! Putting a finished file in the place of another, in a folder a jailed
//! process may write, where that process may have put anything there.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

/// What is added to a file's name while its next content is written.
const STAGED_SUFFIX: &str = ".eawf-new";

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

/// Replaces the file `path` with one that holds `bytes` and that only the
/// user of this process can open, whatever stood there before: mode 0600 on
/// Unix, on Windows the access list of [`crate::acl::plan`], which also
/// admits `SYSTEM`.
///
/// The bytes are written and synced to a new file beside `path`, which has
/// that access from its creation on, and which [`put_in_place`] then moves.
/// A file an interrupted call left beside `path` is removed first, and a
/// failed call leaves none.
///
/// # Errors
///
/// Returns the system's error when the folder of `path` is missing or not
/// writable, or `path` is a folder; what stood at `path` is then unchanged.
pub fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut staged = path.as_os_str().to_owned();
    staged.push(STAGED_SUFFIX);
    let staged = PathBuf::from(staged);
    match fs::remove_file(&staged) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        Ok(()) | Err(_) => {}
    }
    let written = create_private(&staged)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
        .and_then(|()| put_in_place(&staged, path));
    if written.is_err() {
        // The write's own error is the one reported.
        let _ = fs::remove_file(&staged);
    }
    written
}

/// Has the system write the names in the folder `path` to its disk, which
/// Windows does by itself.
///
/// # Errors
///
/// Returns the system's error.
pub fn sync_names(path: &Path) -> io::Result<()> {
    if cfg!(windows) {
        return Ok(());
    }
    fs::File::open(path)?.sync_all()
}

/// Creates the file `path`, which must not exist, a link included, for its
/// owner alone.
#[cfg(unix)]
fn create_private(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

#[cfg(windows)]
use crate::windows::acl::create_private;

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::{put_in_place, write_private};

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

    /// Asserts that only this user, and on Windows `SYSTEM`, can open `file`.
    #[cfg(unix)]
    fn assert_private(file: &Path) -> TestResult {
        use std::os::unix::fs::PermissionsExt as _;

        let mode = fs::metadata(file)?.permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{mode:o}");
        Ok(())
    }

    #[cfg(windows)]
    fn assert_private(file: &Path) -> TestResult {
        use crate::acl::{FULL_CONTROL, Kind, SYSTEM};
        use crate::sid::current_user_sid;

        // A file passes no entry on, so its inheritance flags mean nothing.
        let list = crate::windows::acl::read(file)?;
        assert!(list.protected);
        let entries: Vec<_> = list
            .entries
            .iter()
            .map(|entry| (entry.kind, entry.sid.as_str(), entry.mask))
            .collect();
        let owner = current_user_sid()?;
        let full = |sid| (Kind::Allow, sid, FULL_CONTROL);
        assert_eq!(entries, [full(owner.as_str()), full(SYSTEM)]);
        Ok(())
    }

    #[test]
    fn a_private_file_is_owner_only_and_replaces_a_wider_one_whole() -> TestResult {
        let scratch = Scratch::new("private")?;
        let file = scratch.0.join("file");
        fs::write(&file, "an earlier, longer text")?;
        for text in ["new", "newer", ""] {
            write_private(&file, text.as_bytes())?;
            assert_eq!(fs::read_to_string(&file)?, text);
            assert_private(&file)?;
        }
        // Beside the file stand only `staged` and `target`.
        assert_eq!(fs::read_dir(&scratch.0)?.count(), 3);
        Ok(())
    }

    #[test]
    fn a_leftover_staged_file_lends_a_private_one_no_access() -> TestResult {
        let scratch = Scratch::new("leftover")?;
        let file = scratch.0.join("file");
        let leftover = scratch.0.join("file.eawf-new");
        fs::write(&leftover, "a leftover, longer than the new text")?;
        write_private(&file, b"new")?;
        assert_eq!(fs::read_to_string(&file)?, "new");
        assert_private(&file)?;
        assert!(!leftover.exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_private_file_is_written_through_no_link() -> TestResult {
        let scratch = Scratch::new("private-link")?;
        let file = scratch.0.join("file");
        let kept = scratch.0.join("target").join("kept");
        std::os::unix::fs::symlink(&kept, &file)?;
        std::os::unix::fs::symlink(&kept, scratch.0.join("file.eawf-new"))?;
        write_private(&file, b"new")?;
        assert!(fs::symlink_metadata(&file)?.is_file());
        assert_eq!(fs::read_to_string(&file)?, "new");
        assert_eq!(fs::read_to_string(&kept)?, "kept");
        assert_private(&file)
    }

    #[test]
    fn a_private_file_that_cannot_be_put_in_place_leaves_nothing_behind() -> TestResult {
        let scratch = Scratch::new("private-folder")?;
        fs::create_dir(scratch.0.join("file"))?;
        assert!(write_private(&scratch.0.join("file"), b"new").is_err());
        assert!(scratch.0.join("file").is_dir());
        assert!(!scratch.0.join("file.eawf-new").exists());

        let missing = write_private(&scratch.0.join("absent").join("file"), b"new")
            .map_err(|error| error.kind());
        assert_eq!(missing, Err(std::io::ErrorKind::NotFound));
        Ok(())
    }
}
