//! The service units that start the hub of one instance: on Linux a
//! systemd socket and service unit that start it on the first connection
//! to its socket, on macOS a launchd agent with a `Sockets` entry, and on
//! Windows a per-user autostart value under the `Run` key.
//!
//! Each unit names the `eawfd` in the instance's `bin_dir` by its absolute
//! path, so the supervisor never resolves the binary through `PATH`. This
//! module renders, writes, removes and reads back the units and tells
//! whether an installed one still names that binary; resolving the unit
//! folder and enabling the units is the caller's.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// The name of the systemd units before `@<instance>`.
const SYSTEMD_PREFIX: &str = "eawf-hub@";

/// The launchd label before the instance.
const LAUNCHD_PREFIX: &str = "dev.eawf.hub.";

/// The autostart value name of the `default` instance; any other instance
/// appends `-<instance>`.
const RUN_VALUE_PREFIX: &str = "eawf-hub";

/// The instance whose autostart value carries no suffix.
const DEFAULT_INSTANCE: &str = "default";

/// The mode launchd gives the socket file, owner read and write (0o600).
const LAUNCHD_SOCKET_MODE: u32 = 0o600;

/// The key of the hub's entry in the `Sockets` dictionary of its launchd
/// agent, the name the hub asks launchd for at activation.
pub const LAUNCHD_SOCKET_KEY: &str = "Listeners";

/// The key under `HKEY_CURRENT_USER` whose values Windows runs at logon.
pub const RUN_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Why the units of an instance cannot be rendered.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnitError {
    /// A supervisor resolves a relative path against its own working
    /// folder, so a unit must name absolute ones.
    #[error("{} is not an absolute path", .0.display())]
    Relative(PathBuf),
    /// The path is not UTF-8 or holds a control character, which unit
    /// files cannot carry.
    #[error("{} cannot be written into a unit file", .0.display())]
    Unrepresentable(PathBuf),
}

/// The hub of one instance as its supervisor starts it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HubService {
    instance: String,
    bin_dir: String,
    socket: String,
}

/// One unit file: its file name in the unit folder and its content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitFile {
    /// The file name, such as `eawf-hub@<instance>.service`.
    pub name: String,
    /// The file content.
    pub text: String,
}

/// One value under the Windows [`RUN_KEY`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunValue {
    /// The value name, `eawf-hub` or `eawf-hub-<instance>`.
    pub name: String,
    /// The command line Windows runs at logon.
    pub data: String,
}

/// Whether an instance's hub is supervised by the binary of its `bin_dir`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Supervision {
    /// No unit is installed.
    Missing,
    /// The installed unit runs the `eawfd` of `bin_dir`.
    Current,
    /// The installed unit runs another binary, such as one left by an
    /// earlier install; `None` when no binary can be read from it.
    Stale {
        /// The binary the unit runs.
        binary: Option<PathBuf>,
    },
}

impl HubService {
    /// Describes the hub of `instance`, which must be a valid instance
    /// name, running from `bin_dir` and listening on `socket`.
    ///
    /// `socket` is used by the systemd and launchd units only; pass the
    /// instance's endpoint path on those platforms.
    ///
    /// # Errors
    ///
    /// Returns [`UnitError::Relative`] for a relative `bin_dir` or
    /// `socket` and [`UnitError::Unrepresentable`] for one that is not
    /// UTF-8 or holds a control character.
    pub fn new(instance: &str, bin_dir: &Path, socket: &Path) -> Result<Self, UnitError> {
        Ok(Self {
            instance: instance.to_owned(),
            bin_dir: unit_path(bin_dir)?,
            socket: unit_path(socket)?,
        })
    }

    /// Returns the `eawfd` the systemd and launchd units run.
    #[must_use]
    pub fn eawfd(&self) -> PathBuf {
        PathBuf::from(format!("{}/eawfd", self.bin_dir.trim_end_matches('/')))
    }

    /// Returns the `eawfd.exe` the Windows autostart value runs.
    #[must_use]
    pub fn eawfd_exe(&self) -> PathBuf {
        PathBuf::from(format!(
            "{}\\eawfd.exe",
            self.bin_dir.trim_end_matches(['\\', '/'])
        ))
    }

    /// Renders the systemd user units, the socket unit first: a socket
    /// with `Accept=no` listening on the instance's socket, and the
    /// service it starts, `<bin_dir>/eawfd --instance <instance>` with the
    /// hub's memory limits. The two are named for the instance, so each
    /// instance carries its own binary and socket.
    #[must_use]
    pub fn systemd_units(&self) -> [UnitFile; 2] {
        let unit = format!("{SYSTEMD_PREFIX}{}", self.instance);
        let socket = format!(
            "[Unit]\n\
             Description=eawf hub socket, instance {instance}\n\
             \n\
             [Socket]\n\
             ListenStream={listen}\n\
             SocketMode=0600\n\
             DirectoryMode=0700\n\
             Accept=no\n\
             \n\
             [Install]\n\
             WantedBy=sockets.target\n",
            instance = self.instance,
            listen = self.socket.replace('%', "%%"),
        );
        let service = format!(
            "[Unit]\n\
             Description=eawf hub, instance {instance}\n\
             Requires={unit}.socket\n\
             After={unit}.socket\n\
             \n\
             [Service]\n\
             ExecStart={exec} --instance {instance}\n\
             MemoryHigh=512M\n\
             MemoryMax=1G\n",
            instance = self.instance,
            exec = systemd_quote(&self.eawfd().to_string_lossy()),
        );
        [
            UnitFile {
                name: format!("{unit}.socket"),
                text: socket,
            },
            UnitFile {
                name: format!("{unit}.service"),
                text: service,
            },
        ]
    }

    /// Renders the launchd agent `dev.eawf.hub.<instance>.plist`: it runs
    /// `<bin_dir>/eawfd --instance <instance>` and owns the instance's
    /// socket, which it hands to the hub it starts on the first
    /// connection.
    #[must_use]
    pub fn launchd_agent(&self) -> UnitFile {
        let label = format!("{LAUNCHD_PREFIX}{}", self.instance);
        let text = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">\n\
             <dict>\n\
             \x20 <key>Label</key>\n\
             \x20 <string>{label}</string>\n\
             \x20 <key>ProgramArguments</key>\n\
             \x20 <array>\n\
             \x20   <string>{binary}</string>\n\
             \x20   <string>--instance</string>\n\
             \x20   <string>{instance}</string>\n\
             \x20 </array>\n\
             \x20 <key>Sockets</key>\n\
             \x20 <dict>\n\
             \x20   <key>{key}</key>\n\
             \x20   <dict>\n\
             \x20     <key>SockPathName</key>\n\
             \x20     <string>{socket}</string>\n\
             \x20     <key>SockPathMode</key>\n\
             \x20     <integer>{LAUNCHD_SOCKET_MODE}</integer>\n\
             \x20   </dict>\n\
             \x20 </dict>\n\
             </dict>\n\
             </plist>\n",
            binary = xml_escape(&self.eawfd().to_string_lossy()),
            instance = self.instance,
            key = LAUNCHD_SOCKET_KEY,
            socket = xml_escape(&self.socket),
        );
        UnitFile {
            name: format!("{label}.plist"),
            text,
        }
    }

    /// Renders the Windows autostart value: named `eawf-hub` for the
    /// `default` instance and `eawf-hub-<instance>` otherwise, running
    /// `"<bin_dir>\eawfd.exe" --instance <instance> --background`.
    #[must_use]
    pub fn run_value(&self) -> RunValue {
        let name = if self.instance == DEFAULT_INSTANCE {
            RUN_VALUE_PREFIX.to_owned()
        } else {
            format!("{RUN_VALUE_PREFIX}-{}", self.instance)
        };
        RunValue {
            name,
            data: format!(
                "\"{}\" --instance {} --background",
                self.eawfd_exe().to_string_lossy(),
                self.instance
            ),
        }
    }

    /// Checks an installed systemd service or launchd agent, `None` when
    /// none is installed, against [`HubService::eawfd`].
    #[must_use]
    pub fn check_unit(&self, installed: Option<&UnitFile>) -> Supervision {
        compare(installed.map(UnitFile::binary), &self.eawfd())
    }

    /// Checks an installed autostart value, `None` when none is
    /// installed, against [`HubService::eawfd_exe`].
    #[must_use]
    pub fn check_run_value(&self, installed: Option<&RunValue>) -> Supervision {
        compare(installed.map(RunValue::binary), &self.eawfd_exe())
    }
}

impl UnitFile {
    /// Reads the unit file `name` in `folder`; `None` when it does not
    /// exist.
    ///
    /// # Errors
    ///
    /// Returns the operating system error of the read, and `InvalidData`
    /// for a file that is not UTF-8.
    pub fn read(folder: &Path, name: &str) -> io::Result<Option<Self>> {
        match fs::read_to_string(folder.join(name)) {
            Ok(text) => Ok(Some(Self {
                name: name.to_owned(),
                text,
            })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Returns the binary the unit runs: the first word of a systemd
    /// service's `ExecStart=` or the first `ProgramArguments` string of a
    /// launchd agent. `None` for a socket unit and for a unit naming none.
    #[must_use]
    pub fn binary(&self) -> Option<PathBuf> {
        if self.name.ends_with(".service") {
            let exec = self
                .text
                .lines()
                .find_map(|line| line.trim().strip_prefix("ExecStart="))?;
            systemd_first_word(exec).map(PathBuf::from)
        } else if self.name.ends_with(".plist") {
            let (_, rest) = self.text.split_once("<key>ProgramArguments</key>")?;
            let (_, rest) = rest.split_once("<string>")?;
            let (binary, _) = rest.split_once("</string>")?;
            Some(PathBuf::from(xml_unescape(binary)))
        } else {
            None
        }
    }
}

impl RunValue {
    /// Returns the binary the value runs: its quoted first word, or its
    /// first word when unquoted. `None` for an empty value.
    #[must_use]
    pub fn binary(&self) -> Option<PathBuf> {
        let data = self.data.trim_start();
        let binary = match data.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').map_or(quoted, |(binary, _)| binary),
            None => data.split_whitespace().next()?,
        };
        Some(PathBuf::from(binary))
    }
}

/// Writes `units` into `folder`, creating it, each through a temporary
/// file renamed into place so a supervisor never reads half a unit.
///
/// # Errors
///
/// Returns the operating system error of the first folder or file that
/// cannot be created, written or renamed.
pub fn write_units(folder: &Path, units: &[UnitFile]) -> io::Result<()> {
    fs::create_dir_all(folder)?;
    for unit in units {
        let partial = folder.join(format!(".{}.partial", unit.name));
        fs::write(&partial, &unit.text)?;
        fs::rename(&partial, folder.join(&unit.name))?;
    }
    Ok(())
}

/// Removes the files of `units` from `folder`; a file already gone is
/// skipped.
///
/// # Errors
///
/// Returns the operating system error of the first file that exists but
/// cannot be removed.
pub fn remove_units(folder: &Path, units: &[UnitFile]) -> io::Result<()> {
    for unit in units {
        match fs::remove_file(folder.join(&unit.name)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

/// Returns `path` as unit text: absolute, UTF-8 and free of control
/// characters.
fn unit_path(path: &Path) -> Result<String, UnitError> {
    if !path.is_absolute() {
        return Err(UnitError::Relative(path.to_path_buf()));
    }
    path.to_str()
        .filter(|text| !text.chars().any(char::is_control))
        .map(str::to_owned)
        .ok_or_else(|| UnitError::Unrepresentable(path.to_path_buf()))
}

/// Quotes `word` as one systemd command-line word: C escapes for `\` and
/// `"`, and doubled `%` and `$`, which systemd would expand.
fn systemd_quote(word: &str) -> String {
    let mut quoted = String::with_capacity(word.len() + 2);
    quoted.push('"');
    for c in word.chars() {
        match c {
            '\\' => quoted.push_str("\\\\"),
            '"' => quoted.push_str("\\\""),
            '%' => quoted.push_str("%%"),
            '$' => quoted.push_str("$$"),
            other => quoted.push(other),
        }
    }
    quoted.push('"');
    quoted
}

/// Reads the first word of a systemd command line, quoted as
/// [`systemd_quote`] writes it or bare; `None` for an empty line or an
/// unclosed quote.
fn systemd_first_word(line: &str) -> Option<String> {
    let line = line.trim_start();
    let mut word = String::new();
    let mut chars = line.chars().peekable();
    if chars.peek() == Some(&'"') {
        chars.next();
        loop {
            match chars.next()? {
                '"' => break,
                '\\' => word.push(chars.next()?),
                other => word.push(other),
            }
        }
    } else {
        word.extend(chars.take_while(|c| !c.is_whitespace()));
    }
    let word = word.replace("%%", "%").replace("$$", "$");
    (!word.is_empty()).then_some(word)
}

/// Escapes the characters XML reserves in element text.
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Reverses [`xml_escape`].
fn xml_unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Compares the binary read from an installed unit with `expected`.
fn compare(installed: Option<Option<PathBuf>>, expected: &Path) -> Supervision {
    match installed {
        None => Supervision::Missing,
        Some(Some(binary)) if binary == expected => Supervision::Current,
        Some(binary) => Supervision::Stale { binary },
    }
}

#[cfg(windows)]
pub use registry::{read_run_value, remove_run_value, write_run_value};

#[cfg(windows)]
mod registry {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::{OsStrExt as _, OsStringExt as _};
    use std::ptr;

    use windows_sys::Win32::Foundation::ERROR_FILE_NOT_FOUND;
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
    };

    use super::RunValue;

    /// Returns `text` as a NUL-terminated UTF-16 string.
    fn wide(text: &str) -> Vec<u16> {
        OsStr::new(text).encode_wide().chain([0]).collect()
    }

    /// Maps a registry status to a result.
    fn status(code: u32) -> io::Result<()> {
        if code == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(
                i32::try_from(code).unwrap_or(i32::MAX),
            ))
        }
    }

    /// Writes `value` under `HKEY_CURRENT_USER\<subkey>`, creating the key;
    /// production callers pass [`super::RUN_KEY`].
    ///
    /// # Errors
    ///
    /// Returns the operating system error of the write, or `InvalidInput`
    /// for data too long for a registry value.
    #[allow(unsafe_code)]
    pub fn write_run_value(subkey: &str, value: &RunValue) -> io::Result<()> {
        let (subkey, name, data) = (wide(subkey), wide(&value.name), wide(&value.data));
        let bytes = u32::try_from(data.len() * 2)
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        // SAFETY: the three strings are NUL-terminated and outlive the
        // call, and `bytes` is the byte length of `data`.
        status(unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                subkey.as_ptr(),
                name.as_ptr(),
                REG_SZ,
                data.as_ptr().cast(),
                bytes,
            )
        })
    }

    /// Reads the value `name` under `HKEY_CURRENT_USER\<subkey>`; `None`
    /// when the key or the value does not exist.
    ///
    /// # Errors
    ///
    /// Returns the operating system error of the read, such as for a value
    /// that is not a string.
    #[allow(unsafe_code)]
    pub fn read_run_value(subkey: &str, name: &str) -> io::Result<Option<RunValue>> {
        let (wide_subkey, wide_name) = (wide(subkey), wide(name));
        let mut bytes: u32 = 0;
        // SAFETY: both strings are NUL-terminated and outlive the call; a
        // null data pointer asks only for the size, written to `bytes`.
        let code = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                wide_subkey.as_ptr(),
                wide_name.as_ptr(),
                RRF_RT_REG_SZ,
                ptr::null_mut(),
                ptr::null_mut(),
                &raw mut bytes,
            )
        };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(None);
        }
        status(code)?;
        let mut data = vec![0u16; usize::try_from(bytes).unwrap_or(0).div_ceil(2)];
        // SAFETY: `data` holds `bytes` bytes and outlives the call, which
        // writes at most `bytes` bytes and the length it wrote.
        status(unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                wide_subkey.as_ptr(),
                wide_name.as_ptr(),
                RRF_RT_REG_SZ,
                ptr::null_mut(),
                data.as_mut_ptr().cast(),
                &raw mut bytes,
            )
        })?;
        let end = data
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(data.len());
        let data = std::ffi::OsString::from_wide(&data[..end])
            .into_string()
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        Ok(Some(RunValue {
            name: name.to_owned(),
            data,
        }))
    }

    /// Removes the value `name` under `HKEY_CURRENT_USER\<subkey>`; a value
    /// already gone is no error.
    ///
    /// # Errors
    ///
    /// Returns the operating system error of the removal.
    #[allow(unsafe_code)]
    pub fn remove_run_value(subkey: &str, name: &str) -> io::Result<()> {
        let (subkey, name) = (wide(subkey), wide(name));
        // SAFETY: both strings are NUL-terminated and outlive the call.
        let code = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, subkey.as_ptr(), name.as_ptr()) };
        if code == ERROR_FILE_NOT_FOUND {
            return Ok(());
        }
        status(code)
    }
}
