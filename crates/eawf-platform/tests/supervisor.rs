//! The hub's service units: rendered from an instance's absolute
//! `bin_dir` and socket, written into and read back from a temporary unit
//! folder, and checked against `bin_dir`. No test writes into a real unit
//! folder or the real autostart key.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use eawf_platform::supervisor::{
    HubService, LAUNCHD_SOCKET_KEY, RunValue, Supervision, UnitError, UnitFile, remove_units,
    write_units,
};

/// The systemd unit name of instance `dev`, without its suffix; built
/// from two parts so no source line reads as an address.
const UNIT: &str = concat!("eawf-hub", "@", "dev");

type TestResult = Result<(), Box<dyn std::error::Error>>;

/// A fresh folder under the system's temporary folder, removed on drop.
struct TempFolder(PathBuf);

impl TempFolder {
    fn new() -> io::Result<Self> {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "eawf-supervisor-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        fs::create_dir_all(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TempFolder {
    fn drop(&mut self) {
        // Best effort: a leftover folder under the temporary folder harms
        // no later test, each of which takes a fresh name.
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The hub of `instance` running from `bin_dir`, listening on a socket in
/// `root`.
fn service(instance: &str, root: &Path, bin_dir: &Path) -> Result<HubService, UnitError> {
    HubService::new(instance, bin_dir, &root.join("run").join("hub.sock"))
}

#[test]
fn supervisor_units_run_eawfd_from_bin_dir() -> TestResult {
    let root = TempFolder::new()?;
    let bin_dir = root.0.join("bin");
    let hub = service("dev", &root.0, &bin_dir)?;
    let socket = root.0.join("run").join("hub.sock");
    let [socket_unit, service_unit] = hub.systemd_units();
    assert_eq!(socket_unit.name, format!("{UNIT}.socket"));
    assert_eq!(service_unit.name, format!("{UNIT}.service"));
    assert!(socket_unit.text.lines().any(|line| line == "Accept=no"));
    assert!(
        service_unit
            .text
            .lines()
            .any(|line| line == "MemoryHigh=512M")
    );
    assert!(service_unit.text.lines().any(|line| line == "MemoryMax=1G"));
    assert!(!service_unit.text.contains("Slice="));
    assert_eq!(
        hub.eawfd(),
        PathBuf::from(format!("{}/eawfd", bin_dir.display()))
    );
    assert_eq!(service_unit.binary(), Some(hub.eawfd()));
    assert!(
        service_unit
            .text
            .contains(&format!("Requires={UNIT}.socket\n"))
    );
    if cfg!(unix) {
        let listen = format!("ListenStream={}", socket.display());
        assert!(socket_unit.text.lines().any(|line| line == listen));
        let exec = format!("ExecStart=\"{}/eawfd\" --instance dev", bin_dir.display());
        assert!(service_unit.text.lines().any(|line| line == exec));
    }
    Ok(())
}

#[test]
fn supervisor_units_launchd_agent_names_the_same_binary_and_socket() -> TestResult {
    let root = TempFolder::new()?;
    let bin_dir = root.0.join("bin");
    let hub = service("dev", &root.0, &bin_dir)?;
    let agent = hub.launchd_agent();
    assert_eq!(agent.name, "dev.eawf.hub.dev.plist");
    assert!(agent.text.contains("<string>dev.eawf.hub.dev</string>"));
    assert_eq!(agent.binary(), Some(hub.eawfd()));
    assert!(
        agent
            .text
            .contains("<string>--instance</string>\n    <string>dev</string>")
    );
    let sockets = format!(
        "<key>Sockets</key>\n  <dict>\n    <key>{LAUNCHD_SOCKET_KEY}</key>\n    <dict>\n      <key>SockPathName</key>\n      <string>{}</string>",
        root.0.join("run").join("hub.sock").display()
    );
    assert!(agent.text.contains(&sockets), "{}", agent.text);
    assert!(agent.text.contains("<integer>384</integer>"));
    Ok(())
}

#[test]
fn supervisor_units_windows_run_value_names_eawfd_exe_in_bin_dir() -> TestResult {
    let root = TempFolder::new()?;
    let bin_dir = root.0.join("bin");
    let default = service("default", &root.0, &bin_dir)?.run_value();
    assert_eq!(default.name, "eawf-hub");
    let other = service("dev", &root.0, &bin_dir)?;
    let value = other.run_value();
    assert_eq!(value.name, "eawf-hub-dev");
    let exe = format!("{}\\eawfd.exe", bin_dir.display());
    assert_eq!(value.data, format!("\"{exe}\" --instance dev --background"));
    assert_eq!(value.binary(), Some(PathBuf::from(&exe)));
    assert_eq!(other.eawfd_exe(), PathBuf::from(exe));
    Ok(())
}

#[test]
fn supervisor_units_report_a_unit_naming_another_binary_stale() -> TestResult {
    let root = TempFolder::new()?;
    let folder = root.0.join("units");
    let old = service("dev", &root.0, &root.0.join("old"))?;
    let new = service("dev", &root.0, &root.0.join("new"))?;
    let service_name = &new.systemd_units()[1].name;
    assert_eq!(new.check_unit(None), Supervision::Missing);
    write_units(&folder, &old.systemd_units())?;
    let installed = UnitFile::read(&folder, service_name)?;
    assert_eq!(
        new.check_unit(installed.as_ref()),
        Supervision::Stale {
            binary: Some(old.eawfd())
        }
    );
    assert_eq!(old.check_unit(installed.as_ref()), Supervision::Current);
    write_units(&folder, &[old.launchd_agent()])?;
    let agent = UnitFile::read(&folder, &new.launchd_agent().name)?;
    assert_eq!(
        new.check_unit(agent.as_ref()),
        Supervision::Stale {
            binary: Some(old.eawfd())
        }
    );
    let value = old.run_value();
    assert_eq!(
        new.check_run_value(Some(&value)),
        Supervision::Stale {
            binary: Some(old.eawfd_exe())
        }
    );
    assert_eq!(old.check_run_value(Some(&value)), Supervision::Current);
    assert_eq!(new.check_run_value(None), Supervision::Missing);
    let socket_only = UnitFile::read(&folder, &new.systemd_units()[0].name)?;
    assert_eq!(
        new.check_unit(socket_only.as_ref()),
        Supervision::Stale { binary: None }
    );
    Ok(())
}

#[test]
fn supervisor_units_write_read_back_and_remove() -> TestResult {
    let root = TempFolder::new()?;
    let folder = root.0.join("systemd").join("user");
    let hub = service("dev", &root.0, &root.0.join("bin"))?;
    let units = hub.systemd_units();
    assert_eq!(UnitFile::read(&folder, &units[0].name)?, None);
    write_units(&folder, &units)?;
    for unit in &units {
        assert_eq!(UnitFile::read(&folder, &unit.name)?.as_ref(), Some(unit));
    }
    let mut names: Vec<_> = fs::read_dir(&folder)?
        .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
        .collect::<Result<_, _>>()?;
    names.sort();
    assert_eq!(names, [format!("{UNIT}.service"), format!("{UNIT}.socket")]);
    write_units(&folder, &units)?;
    remove_units(&folder, &units)?;
    assert_eq!(UnitFile::read(&folder, &units[1].name)?, None);
    remove_units(&folder, &units)?;
    write_units(&folder, &[])?;
    assert_eq!(fs::read_dir(&folder)?.count(), 0);
    Ok(())
}

#[test]
fn supervisor_units_refuse_relative_and_unrepresentable_paths() -> TestResult {
    let root = TempFolder::new()?;
    let socket = root.0.join("hub.sock");
    assert_eq!(
        HubService::new("dev", Path::new("bin"), &socket),
        Err(UnitError::Relative(PathBuf::from("bin")))
    );
    assert_eq!(
        HubService::new("dev", &root.0, Path::new("")),
        Err(UnitError::Relative(PathBuf::new()))
    );
    let broken = root.0.join("line\nbreak");
    assert_eq!(
        HubService::new("dev", &broken, &socket),
        Err(UnitError::Unrepresentable(broken))
    );
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt as _;
        let latin1 = root.0.join(OsStr::from_bytes(b"caf\xe9"));
        assert_eq!(
            HubService::new("dev", &root.0, &latin1),
            Err(UnitError::Unrepresentable(latin1))
        );
    }
    Ok(())
}

#[test]
fn supervisor_units_escape_what_systemd_and_xml_would_read_otherwise() -> TestResult {
    let root = TempFolder::new()?;
    let bin_dir = root.0.join("100% $HOME \"q\" a&b <c>");
    let hub = service("dev", &root.0, &bin_dir)?;
    let [_, service_unit] = hub.systemd_units();
    assert!(
        service_unit
            .text
            .contains("100%% $$HOME \\\"q\\\" a&b <c>/eawfd\"")
    );
    assert_eq!(service_unit.binary(), Some(hub.eawfd()));
    let agent = hub.launchd_agent();
    assert!(agent.text.contains("a&amp;b &lt;c&gt;/eawfd</string>"));
    assert_eq!(agent.binary(), Some(hub.eawfd()));
    let percent = HubService::new("dev", &bin_dir, &root.0.join("50%.sock"))?;
    assert!(percent.systemd_units()[0].text.contains("50%%.sock\n"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn supervisor_units_trim_a_trailing_separator_of_bin_dir() -> TestResult {
    let socket = Path::new("/run/hub.sock");
    let trailing = HubService::new("dev", Path::new("/opt/eawf/bin/"), socket)?;
    assert_eq!(trailing.eawfd(), PathBuf::from("/opt/eawf/bin/eawfd"));
    assert_eq!(
        trailing.eawfd_exe(),
        PathBuf::from("/opt/eawf/bin\\eawfd.exe")
    );
    let root = HubService::new("dev", Path::new("/"), socket)?;
    assert_eq!(root.eawfd(), PathBuf::from("/eawfd"));
    Ok(())
}

#[test]
fn supervisor_units_read_no_binary_from_a_unit_naming_none() {
    let unit = |name: &str, text: &str| UnitFile {
        name: name.to_owned(),
        text: text.to_owned(),
    };
    assert_eq!(unit("a.service", "[Service]\n").binary(), None);
    assert_eq!(unit("a.service", "ExecStart=\n").binary(), None);
    assert_eq!(unit("a.service", "ExecStart=\"/opt/eawfd\n").binary(), None);
    assert_eq!(
        unit("a.service", "ExecStart=/opt/eawfd --instance dev\n").binary(),
        Some(PathBuf::from("/opt/eawfd"))
    );
    assert_eq!(unit("a.socket", "ExecStart=/opt/eawfd\n").binary(), None);
    assert_eq!(unit("a.plist", "<plist></plist>").binary(), None);
    let value = |data: &str| RunValue {
        name: "eawf-hub".to_owned(),
        data: data.to_owned(),
    };
    assert_eq!(value("").binary(), None);
    assert_eq!(value("  ").binary(), None);
    assert_eq!(
        value("eawfd.exe --background").binary(),
        Some(PathBuf::from("eawfd.exe"))
    );
    assert_eq!(
        value("\"unclosed").binary(),
        Some(PathBuf::from("unclosed"))
    );
}

#[cfg(windows)]
#[test]
#[allow(unsafe_code)]
fn supervisor_units_round_trip_a_run_value_under_a_throwaway_key() -> TestResult {
    use eawf_platform::supervisor::{read_run_value, remove_run_value, write_run_value};
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RegDeleteKeyW};

    let root = TempFolder::new()?;
    let key = format!(
        "Software\\eawf-test-{}-{}",
        std::process::id(),
        root.0.display().to_string().len()
    );
    let value = service("dev", &root.0, &root.0.join("bin"))?.run_value();
    let written = write_run_value(&key, &value);
    let read = read_run_value(&key, &value.name);
    let removed = remove_run_value(&key, &value.name);
    let gone = read_run_value(&key, &value.name);
    let wide: Vec<u16> = key.encode_utf16().chain([0]).collect();
    // SAFETY: `wide` is a NUL-terminated string that outlives the call.
    unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, wide.as_ptr()) };
    written?;
    assert_eq!(read?, Some(value.clone()));
    removed?;
    assert_eq!(gone?, None);
    remove_run_value(&key, &value.name)?;
    Ok(())
}
