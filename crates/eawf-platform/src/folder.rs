//! An open folder whose entries are looked at, read, renamed and removed
//! relative to it, for a folder another process may swap for a link
//! meanwhile.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::MaybeUninit;
use std::os::fd::{AsRawFd as _, FromRawFd as _, IntoRawFd as _, OwnedFd};
use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;

/// What an entry of a folder is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A regular file.
    File,
    /// A folder.
    Folder,
    /// A symbolic link.
    Link,
    /// A socket.
    Socket,
    /// A FIFO.
    Fifo,
    /// A device.
    Device,
}

/// An open folder. It stays the same folder when its path comes to name
/// another one.
#[derive(Debug)]
pub struct Folder(File);

impl Folder {
    /// Opens the folder `path`, whose last component must be no link. The
    /// folders above it are the caller's to trust.
    ///
    /// # Errors
    ///
    /// Returns the system's error when `path` is missing, no folder, a link
    /// or not readable.
    pub fn open(path: &Path) -> io::Result<Self> {
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)
            .map(Self)
    }

    /// Opens the folder `name` in this one, following no link.
    ///
    /// # Errors
    ///
    /// As [`Folder::open`], and [`io::ErrorKind::InvalidInput`] when `name`
    /// is no plain name.
    pub fn folder(&self, name: &OsStr) -> io::Result<Self> {
        self.opened(&plain(name)?, libc::O_DIRECTORY).map(Self)
    }

    /// Reads the regular file `name` whole, at most `max` bytes of it,
    /// following no link and waiting on no FIFO.
    ///
    /// # Errors
    ///
    /// Returns the system's error, [`io::ErrorKind::NotFound`] when there is
    /// no such entry, and [`io::ErrorKind::InvalidInput`] when `name` is no
    /// plain name or no regular file, or holds more than `max` bytes.
    pub fn read(&self, name: &OsStr, max: u64) -> io::Result<Vec<u8>> {
        let file = self.opened(&plain(name)?, libc::O_NONBLOCK)?;
        if !file.metadata()?.is_file() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        crate::read::at_most(file, max)?.ok_or_else(|| io::ErrorKind::InvalidInput.into())
    }

    /// Opens the entry `name` to read it, following no link, with the
    /// further `flags`; `.` is this folder itself.
    #[allow(unsafe_code)]
    fn opened(&self, name: &CStr, flags: libc::c_int) -> io::Result<File> {
        let flags = flags | libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
        // SAFETY: the folder is an open descriptor and `name` a string with
        // a NUL end; both outlive the call, which keeps neither.
        let opened = unsafe { libc::openat(self.0.as_raw_fd(), name.as_ptr(), flags) };
        if opened < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `openat` returned this descriptor just now, so nothing
        // else owns it.
        Ok(File::from(unsafe { OwnedFd::from_raw_fd(opened) }))
    }

    /// Returns what the entry `name` is, a link itself and not what it
    /// leads to.
    ///
    /// # Errors
    ///
    /// Returns the system's error, [`io::ErrorKind::NotFound`] when there is
    /// no such entry, and [`io::ErrorKind::InvalidInput`] when `name` is no
    /// plain name.
    pub fn kind(&self, name: &OsStr) -> io::Result<Kind> {
        self.stat(name, libc::AT_SYMLINK_NOFOLLOW).map(kind_of)
    }

    /// Returns what the entry `name` is or, when it is a link, leads to.
    ///
    /// # Errors
    ///
    /// As [`Folder::kind`], and when the link leads to nothing.
    pub fn kind_led_to(&self, name: &OsStr) -> io::Result<Kind> {
        self.stat(name, 0).map(kind_of)
    }

    /// Renames the entry `from` to `to`, both in this folder, a link itself
    /// and not what it leads to.
    ///
    /// # Errors
    ///
    /// Returns the system's error, and [`io::ErrorKind::InvalidInput`] when
    /// a name is no plain one.
    #[allow(unsafe_code)]
    pub fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let (from, to) = (plain(from)?, plain(to)?);
        let folder = self.0.as_raw_fd();
        // SAFETY: the folder is an open descriptor and both names are
        // strings with a NUL end; all outlive the call, which keeps none.
        checked(unsafe { libc::renameat(folder, from.as_ptr(), folder, to.as_ptr()) })
    }

    /// Gives the owner of the folder `name` in this one every access to it
    /// where it lacks any, unless `name` is a link.
    ///
    /// # Errors
    ///
    /// Returns the system's error, `ELOOP` when `name` is a link, and
    /// [`io::ErrorKind::InvalidInput`] when it is no plain name.
    #[allow(unsafe_code)]
    pub fn open_to_owner(&self, name: &OsStr) -> io::Result<()> {
        let found = self.stat(name, libc::AT_SYMLINK_NOFOLLOW)?;
        // macOS would change the mode of the link itself.
        if kind_of(found) == Kind::Link {
            return Err(io::Error::from_raw_os_error(libc::ELOOP));
        }
        let mode = found & !libc::S_IFMT;
        if mode & libc::S_IRWXU == libc::S_IRWXU {
            return Ok(());
        }
        let name = plain(name)?;
        // SAFETY: the folder is an open descriptor and `name` a string with
        // a NUL end; both outlive the call, which keeps neither.
        checked(unsafe {
            libc::fchmodat(
                self.0.as_raw_fd(),
                name.as_ptr(),
                mode | libc::S_IRWXU,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })
    }

    /// Removes the entry `name` with all it holds, following no link. A
    /// folder its owner has no full access to is opened to its owner first,
    /// as its entries could not be removed otherwise. An entry in `name` that
    /// is gone meanwhile is passed over.
    ///
    /// # Errors
    ///
    /// Returns the system's first refusal, [`io::ErrorKind::NotFound`] when
    /// there is no such entry, and [`io::ErrorKind::InvalidInput`] when
    /// `name` is no plain name. What was not removed yet stays.
    pub fn remove_all(&self, name: &OsStr) -> io::Result<()> {
        // The open folders from the outermost in, each with its name and the
        // entries left in it. The depth is the choice of who filled `name`,
        // so no call is made per level.
        let mut inside = Vec::new();
        if let Some((folder, left)) = self.entered(name)? {
            inside.push((folder, name.to_owned(), left));
        }
        while let Some((folder, _, left)) = inside.last_mut() {
            let entry = left.pop();
            let done = match &entry {
                Some(entry) => folder.entered(entry),
                None => {
                    let Some((_, name, _)) = inside.pop() else {
                        break;
                    };
                    let parent = inside.last().map_or(self, |(folder, _, _)| folder);
                    parent.unlink(&name, libc::AT_REMOVEDIR).map(|()| None)
                }
            };
            match (done, entry) {
                (Ok(Some((folder, left))), Some(entry)) => inside.push((folder, entry, left)),
                (Err(error), _) if error.kind() != io::ErrorKind::NotFound => return Err(error),
                (Ok(_) | Err(_), _) => {}
            }
        }
        Ok(())
    }

    /// Removes the entry `name` when it is no folder; opens one that is, to
    /// its owner too.
    ///
    /// Returns the open folder and the names of its entries.
    fn entered(&self, name: &OsStr) -> io::Result<Option<(Self, Vec<OsString>)>> {
        if self.kind(name)? != Kind::Folder {
            return self.unlink(name, 0).map(|()| None);
        }
        self.open_to_owner(name)?;
        let folder = self.folder(name)?;
        let names = folder.names()?;
        Ok(Some((folder, names)))
    }

    /// Returns the names of all entries of this folder.
    ///
    /// # Errors
    ///
    /// Returns the system's error when the folder cannot be listed.
    #[allow(unsafe_code)]
    fn names(&self) -> io::Result<Vec<OsString>> {
        // A descriptor of its own, as the listing closes it and has its own
        // place in the folder.
        let listed = self.opened(c".", libc::O_DIRECTORY)?.into_raw_fd();
        // SAFETY: `listed` is an open folder that nothing else owns.
        let stream = unsafe { libc::fdopendir(listed) };
        if stream.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: a refused `fdopendir` leaves the descriptor to the
            // caller, which takes it back here once.
            drop(unsafe { OwnedFd::from_raw_fd(listed) });
            return Err(error);
        }
        let mut names = Vec::new();
        let ended = loop {
            // SAFETY: the pointer is this thread's own error number. `readdir`
            // changes it on an error only, which tells one from the end.
            unsafe { *error_number() = 0 };
            // SAFETY: `stream` is open and used by this thread alone.
            let entry = unsafe { libc::readdir(stream) };
            if entry.is_null() {
                let error = io::Error::last_os_error();
                break match error.raw_os_error() {
                    Some(0) => Ok(()),
                    Some(_) | None => Err(error),
                };
            }
            // SAFETY: `readdir` returned an entry, whose name ends with NUL
            // and stays valid until the next call on `stream`.
            let name = unsafe { CStr::from_ptr((&raw const (*entry).d_name).cast()) };
            if !matches!(name.to_bytes(), b"." | b"..") {
                names.push(OsString::from_vec(name.to_bytes().to_vec()));
            }
        };
        // SAFETY: `stream` is open and not used after this, which closes the
        // descriptor too.
        unsafe { libc::closedir(stream) };
        ended.map(|()| names)
    }

    /// Removes the entry `name`, a link itself: an empty folder when `flags`
    /// is `AT_REMOVEDIR`, anything else when it is 0.
    #[allow(unsafe_code)]
    fn unlink(&self, name: &OsStr, flags: libc::c_int) -> io::Result<()> {
        let name = plain(name)?;
        // SAFETY: the folder is an open descriptor and `name` a string with
        // a NUL end; both outlive the call, which keeps neither.
        checked(unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), flags) })
    }

    /// Returns the type and permission bits of `name`, as `flags` say.
    #[allow(unsafe_code)]
    fn stat(&self, name: &OsStr, flags: libc::c_int) -> io::Result<libc::mode_t> {
        let name = plain(name)?;
        let mut found = MaybeUninit::<libc::stat>::uninit();
        // SAFETY: the folder is an open descriptor, `name` a string with a
        // NUL end and `found` room for one record; all outlive the call.
        checked(unsafe {
            libc::fstatat(self.0.as_raw_fd(), name.as_ptr(), found.as_mut_ptr(), flags)
        })?;
        // SAFETY: `fstatat` succeeded, so it filled the record.
        Ok(unsafe { found.assume_init() }.st_mode)
    }
}

/// Returns `name` for a system call when it names an entry of a folder and
/// nothing beyond it.
fn plain(name: &OsStr) -> io::Result<CString> {
    let bytes = name.as_bytes();
    if matches!(bytes, b"" | b"." | b"..") || bytes.contains(&b'/') {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(CString::new(bytes)?)
}

/// Returns where this thread's error number is.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn error_number() -> *mut libc::c_int {
    // SAFETY: the call takes nothing and has no effect.
    unsafe { libc::__errno_location() }
}

/// Returns where this thread's error number is.
#[cfg(not(target_os = "linux"))]
#[allow(unsafe_code)]
fn error_number() -> *mut libc::c_int {
    // SAFETY: the call takes nothing and has no effect.
    unsafe { libc::__error() }
}

/// Returns the error of a system call that answered `status`.
fn checked(status: libc::c_int) -> io::Result<()> {
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

const fn kind_of(mode: libc::mode_t) -> Kind {
    match mode & libc::S_IFMT {
        libc::S_IFREG => Kind::File,
        libc::S_IFDIR => Kind::Folder,
        libc::S_IFLNK => Kind::Link,
        libc::S_IFSOCK => Kind::Socket,
        libc::S_IFIFO => Kind::Fifo,
        _ => Kind::Device,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::io;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::PathBuf;

    use super::{Folder, Kind};

    /// A folder of the test `name`, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> io::Result<Self> {
            let path =
                std::env::temp_dir().join(format!("eawf-folder-{name}-{}", std::process::id()));
            fs::create_dir(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_folder_swapped_for_a_link_is_still_the_one_that_was_opened() -> io::Result<()> {
        let root = Scratch::new("swap")?;
        let (inside, outside) = (root.0.join("inside"), root.0.join("outside"));
        for folder in [&inside, &outside] {
            fs::create_dir(folder)?;
            fs::write(folder.join("file"), "")?;
        }
        let open = Folder::open(&root.0)?.folder(OsStr::new("inside"))?;
        fs::rename(&inside, root.0.join("moved"))?;
        symlink(&outside, &inside)?;

        open.rename(OsStr::new("file"), OsStr::new("aside"))?;

        assert!(outside.join("file").exists());
        assert!(root.0.join("moved/aside").exists());
        Ok(())
    }

    #[test]
    fn a_link_is_neither_opened_nor_given_another_mode() -> io::Result<()> {
        let root = Scratch::new("link")?;
        let target = root.0.join("target");
        fs::create_dir(&target)?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o500))?;
        symlink(&target, root.0.join("link"))?;
        let folder = Folder::open(&root.0)?;
        let link = OsStr::new("link");

        assert!(Folder::open(&root.0.join("link")).is_err());
        assert!(folder.folder(link).is_err());
        let refused = folder.open_to_owner(link).err();
        let refused = refused.and_then(|error| error.raw_os_error());
        assert_eq!(refused, Some(libc::ELOOP));
        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o500);
        assert_eq!(folder.kind(link)?, Kind::Link);
        assert_eq!(folder.kind_led_to(link)?, Kind::Folder);

        folder.open_to_owner(OsStr::new("target"))?;
        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o700);
        Ok(())
    }

    #[test]
    fn a_folder_is_removed_with_all_it_holds_and_what_its_links_name_is_not() -> io::Result<()> {
        let root = Scratch::new("remove")?;
        let (inside, outside) = (root.0.join("inside"), root.0.join("outside"));
        let (deep, shut) = (inside.join("a/b"), inside.join("shut"));
        for folder in [&outside, &deep, &shut] {
            fs::create_dir_all(folder)?;
            fs::write(folder.join("file"), "")?;
        }
        // More than one read of the system's gives.
        for number in 0..2000 {
            fs::write(deep.join(format!("file-with-a-longer-name-{number}")), "")?;
        }
        symlink(&outside, deep.join("to-a-folder"))?;
        symlink(outside.join("file"), deep.join("to-a-file"))?;
        symlink("nowhere", deep.join("to-nothing"))?;
        for (folder, mode) in [
            (&deep, 0o500),
            (&inside.join("a"), 0o500),
            (&shut, 0o000),
            (&outside, 0o500),
        ] {
            fs::set_permissions(folder, fs::Permissions::from_mode(mode))?;
        }
        let folder = Folder::open(&root.0)?;

        let removed = folder.remove_all(OsStr::new("inside"));

        let mode = fs::metadata(&outside)?.permissions().mode() & 0o777;
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o700))?;
        removed?;
        assert!(!inside.exists());
        assert!(outside.join("file").exists());
        assert_eq!(mode, 0o500);
        symlink(&outside, &inside)?;
        folder.remove_all(OsStr::new("inside"))?;
        assert!(fs::symlink_metadata(&inside).is_err());
        assert!(outside.join("file").exists());
        let missing = folder.remove_all(OsStr::new("inside"));
        assert_eq!(
            missing.err().map(|error| error.kind()),
            Some(io::ErrorKind::NotFound)
        );
        Ok(())
    }

    /// As deep as the open files of a macOS process allow; a call per level
    /// would need more than the small stack.
    #[test]
    fn a_deep_folder_is_removed_on_a_small_stack() -> io::Result<()> {
        let root = Scratch::new("deep")?;
        let deep: PathBuf = std::iter::repeat_n("d", 150).collect();
        fs::create_dir_all(root.0.join("top").join(deep))?;
        let folder = Folder::open(&root.0)?;

        let removed = std::thread::Builder::new()
            .stack_size(64 << 10)
            .spawn(move || folder.remove_all(OsStr::new("top")))?
            .join();

        removed.map_err(|_| io::ErrorKind::Other)??;
        assert!(!root.0.join("top").exists());
        Ok(())
    }

    #[test]
    fn only_a_regular_file_of_the_given_length_is_read() -> io::Result<()> {
        let root = Scratch::new("read")?;
        fs::write(root.0.join("file"), "four")?;
        fs::create_dir(root.0.join("folder"))?;
        symlink(root.0.join("file"), root.0.join("link"))?;
        let made = std::process::Command::new("mkfifo")
            .arg(root.0.join("fifo"))
            .status()?;
        assert!(made.success());
        let folder = Folder::open(&root.0)?;
        let read = |name: &str, max| {
            folder
                .read(OsStr::new(name), max)
                .map_err(|error| error.kind())
        };

        assert_eq!(read("file", 4), Ok(b"four".to_vec()));
        assert_eq!(read("file", 3), Err(io::ErrorKind::InvalidInput));
        assert_eq!(read("folder", 4), Err(io::ErrorKind::InvalidInput));
        assert_eq!(read("fifo", 4), Err(io::ErrorKind::InvalidInput));
        assert_eq!(read("missing", 4), Err(io::ErrorKind::NotFound));
        assert!(read("link", 4).is_err());
        Ok(())
    }

    #[test]
    fn a_name_that_leaves_the_folder_is_refused() -> io::Result<()> {
        let root = Scratch::new("name")?;
        let folder = Folder::open(&root.0)?;
        for name in ["", ".", "..", "a/b", "/tmp", "a\0b"] {
            let kind = folder
                .kind(OsStr::new(name))
                .err()
                .map(|error| error.kind());
            assert_eq!(kind, Some(io::ErrorKind::InvalidInput), "{name:?}");
            let removed = folder.remove_all(OsStr::new(name));
            let removed = removed.err().map(|error| error.kind());
            assert_eq!(removed, Some(io::ErrorKind::InvalidInput), "{name:?}");
        }
        let missing = folder.kind(OsStr::new("missing"));
        assert_eq!(
            missing.err().map(|error| error.kind()),
            Some(io::ErrorKind::NotFound)
        );
        Ok(())
    }
}
