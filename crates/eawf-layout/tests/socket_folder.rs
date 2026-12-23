//! The ownership, type and mode check of a short-root hub socket folder,
//! run against real folders under `/tmp`.
#![cfg(unix)]

use std::fs;
use std::io::{self, Read as _};
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use std::os::unix::net::{UnixListener, UnixStream};

use eawf_layout::{
    SocketAccess, SocketConnectError, SocketFolderError, SocketFolderFault, SocketFolderReading,
    connect_socket, connect_socket_with, private_socket_folder,
};

/// A short-root folder name, `/tmp/eawf-<16 hex>`, unique to this test
/// process and call, removed on drop whatever it became.
struct ShortFolder(PathBuf);

impl ShortFolder {
    fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.subsec_nanos());
        let key = (u64::from(std::process::id()) << 40)
            ^ (u64::from(NEXT.fetch_add(1, Ordering::Relaxed)) << 32)
            ^ u64::from(nanos);
        Self(PathBuf::from(format!("/tmp/eawf-{key:016x}")))
    }

    fn socket(&self) -> PathBuf {
        self.0.join("hub.sock")
    }
}

impl Drop for ShortFolder {
    fn drop(&mut self) {
        match fs::symlink_metadata(&self.0) {
            Ok(metadata) if metadata.is_dir() => {
                let _ = fs::remove_dir_all(&self.0);
            }
            Ok(_) => {
                let _ = fs::remove_file(&self.0);
            }
            Err(_) => {}
        }
    }
}

fn mode(path: &Path) -> io::Result<u32> {
    Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o777)
}

fn fault(result: Result<(), SocketFolderError>, folder: &Path) -> Option<SocketFolderFault> {
    match result {
        Ok(()) => None,
        Err(error) => {
            assert_eq!(error.folder, folder);
            Some(error.fault)
        }
    }
}

#[test]
fn socket_folder_bind_creates_a_missing_short_root_folder_owner_only_and_accepts_it()
-> io::Result<()> {
    let folder = ShortFolder::new();
    private_socket_folder(&folder.socket(), SocketAccess::Bind).map_err(io::Error::other)?;
    assert!(fs::symlink_metadata(&folder.0)?.is_dir());
    assert_eq!(mode(&folder.0)?, 0o700);
    private_socket_folder(&folder.socket(), SocketAccess::Bind).map_err(io::Error::other)?;
    private_socket_folder(&folder.socket(), SocketAccess::Connect).map_err(io::Error::other)?;
    Ok(())
}

#[test]
fn socket_folder_connect_passes_a_missing_short_root_folder_and_creates_nothing() -> io::Result<()>
{
    let folder = ShortFolder::new();
    private_socket_folder(&folder.socket(), SocketAccess::Connect).map_err(io::Error::other)?;
    assert!(fs::symlink_metadata(&folder.0).is_err());
    Ok(())
}

#[test]
fn socket_folder_open_to_others_is_refused_for_bind_and_connect() -> io::Result<()> {
    for open in [0o777, 0o750, 0o701] {
        let folder = ShortFolder::new();
        fs::create_dir(&folder.0)?;
        fs::set_permissions(&folder.0, fs::Permissions::from_mode(open))?;
        for access in [SocketAccess::Bind, SocketAccess::Connect] {
            assert!(
                matches!(
                    fault(private_socket_folder(&folder.socket(), access), &folder.0),
                    Some(SocketFolderFault::OpenMode { mode }) if mode == open
                ),
                "{open:o} {access:?}"
            );
        }
        assert_eq!(mode(&folder.0)?, open, "the check changed the mode");
    }
    Ok(())
}

#[test]
fn socket_folder_symlink_is_refused_even_to_a_private_folder() -> io::Result<()> {
    let target = ShortFolder::new();
    fs::create_dir(&target.0)?;
    fs::set_permissions(&target.0, fs::Permissions::from_mode(0o700))?;
    let link = ShortFolder::new();
    symlink(&target.0, &link.0)?;
    for access in [SocketAccess::Bind, SocketAccess::Connect] {
        assert!(matches!(
            fault(private_socket_folder(&link.socket(), access), &link.0),
            Some(SocketFolderFault::Symlink)
        ));
    }
    Ok(())
}

#[test]
fn socket_folder_file_is_refused_as_no_folder() -> io::Result<()> {
    let folder = ShortFolder::new();
    fs::write(&folder.0, "")?;
    for access in [SocketAccess::Bind, SocketAccess::Connect] {
        assert!(matches!(
            fault(private_socket_folder(&folder.socket(), access), &folder.0),
            Some(SocketFolderFault::NotFolder)
        ));
    }
    Ok(())
}

#[test]
fn socket_folder_outside_the_short_root_is_not_checked() -> io::Result<()> {
    // A folder of the short-root name, one level too deep to be one.
    let parent = ShortFolder::new();
    let run = parent.0.join("eawf-0123456789abcdef");
    fs::create_dir_all(&run)?;
    fs::set_permissions(&run, fs::Permissions::from_mode(0o777))?;
    for access in [SocketAccess::Bind, SocketAccess::Connect] {
        private_socket_folder(&run.join("hub.sock"), access).map_err(io::Error::other)?;
    }
    assert_eq!(mode(&run)?, 0o777);
    Ok(())
}

/// Plants `folder` as another user could: open to everyone, with a socket
/// listening in it.
fn plant_open_folder(folder: &ShortFolder) -> io::Result<UnixListener> {
    fs::create_dir(&folder.0)?;
    fs::set_permissions(&folder.0, fs::Permissions::from_mode(0o777))?;
    let listener = UnixListener::bind(folder.socket())?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

#[test]
fn socket_folder_connected_refuses_a_folder_planted_after_the_connect_check() -> io::Result<()> {
    let folder = ShortFolder::new();
    private_socket_folder(&folder.socket(), SocketAccess::Connect).map_err(io::Error::other)?;
    let _listener = plant_open_folder(&folder)?;
    let _stream = UnixStream::connect(folder.socket())?;
    assert!(matches!(
        fault(
            private_socket_folder(&folder.socket(), SocketAccess::Connected),
            &folder.0
        ),
        Some(SocketFolderFault::OpenMode { mode: 0o777 })
    ));
    Ok(())
}

#[test]
fn socket_folder_connected_refuses_a_missing_folder() {
    let folder = ShortFolder::new();
    assert!(matches!(
        fault(
            private_socket_folder(&folder.socket(), SocketAccess::Connected),
            &folder.0
        ),
        Some(SocketFolderFault::Io(error)) if error.kind() == io::ErrorKind::NotFound
    ));
}

#[test]
fn socket_folder_connect_socket_refuses_a_planted_folder_before_connecting() -> io::Result<()> {
    let folder = ShortFolder::new();
    let listener = plant_open_folder(&folder)?;
    assert!(matches!(
        connect_socket(&folder.socket()),
        Err(SocketConnectError::Folder(SocketFolderError {
            fault: SocketFolderFault::OpenMode { mode: 0o777 },
            ..
        }))
    ));
    assert_eq!(
        listener.accept().map(|_| ()).map_err(|error| error.kind()),
        Err(io::ErrorKind::WouldBlock),
        "a client reached the planted socket"
    );
    Ok(())
}

#[test]
fn socket_folder_connect_socket_connects_through_a_private_folder() -> io::Result<()> {
    let folder = ShortFolder::new();
    private_socket_folder(&folder.socket(), SocketAccess::Bind).map_err(io::Error::other)?;
    let listener = UnixListener::bind(folder.socket())?;
    let _stream = connect_socket(&folder.socket()).map_err(io::Error::other)?;
    listener.accept()?;
    Ok(())
}

#[test]
fn socket_folder_connect_socket_reports_a_missing_hub_as_a_connect_error() {
    let folder = ShortFolder::new();
    assert!(matches!(
        connect_socket(&folder.socket()),
        Err(SocketConnectError::Connect(error)) if error.kind() == io::ErrorKind::NotFound
    ));
    assert!(fs::symlink_metadata(&folder.0).is_err());
}

#[test]
fn socket_folder_connect_socket_drops_the_stream_through_a_folder_planted_during_the_connect()
-> io::Result<()> {
    let folder = ShortFolder::new();
    let mut planted = None;
    let connected = connect_socket_with(&folder.socket(), |socket| {
        planted = Some(plant_open_folder(&folder)?);
        UnixStream::connect(socket)
    });
    assert!(matches!(
        connected,
        Err(SocketConnectError::Folder(SocketFolderError {
            fault: SocketFolderFault::OpenMode { mode: 0o777 },
            ..
        }))
    ));
    let listener = planted.ok_or_else(|| io::Error::other("the connect never ran"))?;
    let (mut accepted, _) = listener.accept()?;
    // No read timeout: macOS refuses any socket option on a socket whose
    // peer has closed (EINVAL). The client's end is closed or kept by the
    // time the connect returns, so a nonblocking read tells them apart: end
    // of file if it was dropped, `WouldBlock` if it was kept.
    accepted.set_nonblocking(true)?;
    assert_eq!(
        accepted.read(&mut [0; 1]).map_err(|error| error.kind()),
        Ok(0),
        "the client kept its stream"
    );
    Ok(())
}

#[test]
fn socket_folder_owned_by_another_user_is_refused_as_foreign_owner_whatever_its_mode() {
    for (owner, uid) in [(1001, 1000), (0, 1000), (1000, 0), (u32::MAX, 1000)] {
        for mode in [0o700, 0o777] {
            assert!(
                matches!(
                    SocketFolderReading { owner, mode }.check(uid),
                    Err(SocketFolderFault::ForeignOwner { owner: found, uid: me })
                        if found == owner && me == uid
                ),
                "owner {owner} uid {uid} mode {mode:o}"
            );
        }
    }
}

#[test]
fn socket_folder_owned_by_this_user_passes_only_when_private() {
    for uid in [0, 1000] {
        for mode in [0o700, 0o500, 0o000] {
            assert!(
                SocketFolderReading { owner: uid, mode }.check(uid).is_ok(),
                "uid {uid} mode {mode:o}"
            );
        }
        for open in [0o710, 0o701, 0o770] {
            assert!(
                matches!(
                    SocketFolderReading { owner: uid, mode: open }.check(uid),
                    Err(SocketFolderFault::OpenMode { mode }) if mode == open
                ),
                "uid {uid} mode {open:o}"
            );
        }
    }
}

#[test]
fn socket_folder_reading_of_a_real_folder_is_refused_for_any_other_uid() -> io::Result<()> {
    use std::os::unix::fs::MetadataExt as _;

    let folder = ShortFolder::new();
    private_socket_folder(&folder.socket(), SocketAccess::Bind).map_err(io::Error::other)?;
    let metadata = fs::symlink_metadata(&folder.0)?;
    let reading = SocketFolderReading {
        owner: metadata.uid(),
        mode: metadata.mode() & 0o777,
    };
    assert!(reading.check(metadata.uid()).is_ok());
    let other = metadata.uid().wrapping_add(1);
    assert!(matches!(
        reading.check(other),
        Err(SocketFolderFault::ForeignOwner { owner, uid }) if owner == metadata.uid() && uid == other
    ));
    Ok(())
}
