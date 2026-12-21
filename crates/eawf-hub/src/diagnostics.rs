//! The hub's diagnostics files: `hub.json` (pid, version and start time),
//! whose lock also makes the hub the only one of its instance, and the
//! JSON-lines log `log/hub.log`, rotated by size.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek as _, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tracing_subscriber::fmt::MakeWriter;

/// The size past which `hub.log` is rotated: 10 MiB.
pub const LOG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;

/// The log files kept: `hub.log`, `hub.log.1` and `hub.log.2`.
pub const LOG_FILES_KEPT: usize = 3;

/// How long a second start waits for the running hub to finish writing
/// `hub.json`, which it does right after taking the lock.
const PID_WAIT: Duration = Duration::from_secs(2);

/// The pause between two reads of a `hub.json` still being written.
const PID_POLL: Duration = Duration::from_millis(10);

/// The content of `hub.json`, for diagnostics only: no client finds the
/// hub through it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubJson {
    /// The hub's process id.
    pub pid: u32,
    /// The hub binary's package version.
    pub version: String,
    /// When the hub started, RFC 3339 in UTC.
    pub started_at: String,
}

/// The outcome of [`claim`].
#[derive(Debug)]
pub enum Claim {
    /// This process is the instance's hub.
    Held(HubJsonLock),
    /// Another hub of the instance runs, with this pid when its `hub.json`
    /// could be read.
    Running(Option<u32>),
}

/// The exclusive lock on `hub.json`, held for the life of the hub. The
/// operating system releases it when the process ends, however it ends.
#[derive(Debug)]
pub struct HubJsonLock {
    file: File,
}

impl HubJsonLock {
    /// Replaces the content of `hub.json` with `record` and syncs it.
    ///
    /// # Errors
    ///
    /// Returns the operating system error of a failed write or sync.
    pub fn write(&mut self, record: &HubJson) -> io::Result<()> {
        let mut text = serde_json::to_string(record).map_err(io::Error::other)?;
        text.push('\n');
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        self.file.write_all(text.as_bytes())?;
        self.file.sync_data()
    }
}

/// Takes the single-instance claim by locking `hub.json` at `path`,
/// creating the file if needed; its folder must exist.
///
/// The lock rather than the socket decides: binding replaces a stale
/// socket file, which is safe only for the process holding the lock.
///
/// # Errors
///
/// Returns the operating system error when the file cannot be opened or
/// locked for a reason other than another holder.
pub fn claim(path: &Path) -> io::Result<Claim> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Claim::Held(HubJsonLock { file })),
        Err(fs::TryLockError::WouldBlock) => Ok(Claim::Running(running_pid(path))),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Reads the running hub's pid from `hub.json`, waiting up to
/// [`PID_WAIT`] while the file is empty or half written.
fn running_pid(path: &Path) -> Option<u32> {
    let deadline = Instant::now() + PID_WAIT;
    loop {
        let parsed = fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<HubJson>(&bytes).ok());
        if let Some(record) = parsed {
            return Some(record.pid);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(PID_POLL);
    }
}

/// The hub log: JSON lines appended to `hub.log`, rotated once a write
/// would carry it past [`LOG_ROTATE_BYTES`], keeping [`LOG_FILES_KEPT`]
/// files.
#[derive(Debug)]
pub struct HubLog {
    path: PathBuf,
    current: Mutex<Current>,
}

/// The open `hub.log` and its length. The file is closed while it is
/// rotated, because Windows renames no file that is open.
#[derive(Debug)]
struct Current {
    file: Option<File>,
    len: u64,
}

impl HubLog {
    /// Opens the log at `path` for appending, creating it and its folder.
    ///
    /// # Errors
    ///
    /// Returns the operating system error when the folder or the file
    /// cannot be created or read.
    pub fn open(path: &Path) -> io::Result<Self> {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        Ok(Self {
            path: path.to_path_buf(),
            current: Mutex::new(open_current(path)?),
        })
    }

    /// Returns the path of rotated file `index`: `hub.log.<index>`.
    fn rotated(&self, index: usize) -> PathBuf {
        let mut name = self.path.clone().into_os_string();
        name.push(format!(".{index}"));
        PathBuf::from(name)
    }

    /// Shifts `hub.log.1` to `hub.log.2` and so on, dropping the oldest,
    /// moves `hub.log` to `hub.log.1` and opens a fresh `hub.log`.
    fn rotate(&self, current: &mut Current) -> io::Result<()> {
        current.file = None;
        remove_if_present(&self.rotated(LOG_FILES_KEPT - 1))?;
        for index in (1..LOG_FILES_KEPT - 1).rev() {
            rename_if_present(&self.rotated(index), &self.rotated(index + 1))?;
        }
        fs::rename(&self.path, self.rotated(1))?;
        *current = open_current(&self.path)?;
        Ok(())
    }
}

/// Opens `path` for appending and reads its length.
fn open_current(path: &Path) -> io::Result<Current> {
    let file = eawf_layout::private_file_options()
        .append(true)
        .create(true)
        .open(path)?;
    let len = file.metadata()?.len();
    Ok(Current {
        file: Some(file),
        len,
    })
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        Ok(()) | Err(_) => Ok(()),
    }
}

fn rename_if_present(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        Ok(()) | Err(_) => Ok(()),
    }
}

impl Write for &HubLog {
    /// Appends `buf` whole, rotating first when it would carry a non-empty
    /// log past [`LOG_ROTATE_BYTES`]; the formatter hands over one whole
    /// line per write, so no line is split across two files.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut current = self.current.lock().unwrap_or_else(PoisonError::into_inner);
        let len = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        if current.len > 0 && current.len.saturating_add(len) > LOG_ROTATE_BYTES {
            self.rotate(&mut current)?;
        }
        if current.file.is_none() {
            // A rotation that failed half way left no file open.
            *current = open_current(&self.path)?;
        }
        if let Some(file) = current.file.as_mut() {
            file.write_all(buf)?;
        }
        current.len = current.len.saturating_add(len);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        match self
            .current
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .file
            .as_mut()
        {
            Some(file) => file.flush(),
            None => Ok(()),
        }
    }
}

impl<'a> MakeWriter<'a> for HubLog {
    type Writer = &'a Self;

    fn make_writer(&'a self) -> Self::Writer {
        self
    }
}
