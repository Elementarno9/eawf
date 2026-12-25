//! The MXC backend probe and the classification of the Windows rows setup
//! reads from it.
//!
//! The classifiers are plain code: the Windows caller reads the SDK, the
//! user-level variable names and the Smart App Control state, and hands
//! them in, so each verdict is tested on every platform.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::path::PathBuf;

use eawf_layout::Repo;

use super::request::{PolicyPath, RequestError, UI_POLICY, UiPolicy, command_line};
use crate::{Backend, LaunchError};

/// The hidden argument of `eawfd` that makes it resolve the folder named
/// after it and exit: the program of the backend probe's containers. It
/// proves that a container starts under the Run's UI policy and that paths
/// on the folder's drive resolve inside it, which no reported flag or build
/// number does. With no folder it proves the start alone.
pub const PATH_CHECK: &str = "--path-check";

/// The exit status of [`PATH_CHECK`] when the folder does not resolve. It
/// lies outside eawf's own exit statuses, so no other failure reads as it.
pub const PATH_HIDDEN: u8 = 64;

/// The fix of a failing `jail.backend` row: the builds whose
/// ProcessContainer runs the jail.
const BUILD_FIX: &str = "jailed Runs need MXC ProcessContainer, which Windows 11 24H2 build 26100.9278 or later, 25H2 build 26200.9278 or later and 26H2 build 26300.9550 or later provide; update Windows, then run eawf doctor again";

/// The fix of a host whose containers start but cannot map a path on the
/// system drive back to its drive letter, a Windows defect a cumulative
/// update repairs.
const PATH_FIX: &str = "install the latest Windows cumulative update (KB5135566 of December 8, 2026 or later), then run eawf doctor again";

/// The secret-looking parts of a user-level variable name, matched
/// anywhere in the name, ignoring case.
const SECRET_PARTS: [&str; 10] = [
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "APIKEY",
    "API_KEY",
    "ACCESS_KEY",
    "PRIVATE_KEY",
    "CREDENTIAL",
    "AUTH",
];

/// The secret-looking endings of a user-level variable name, ignoring
/// case.
const SECRET_SUFFIXES: [&str; 2] = ["_KEY", "_PAT"];

/// The outcome of one Windows setup check of the jail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckStatus {
    /// The check passed.
    Ok,
    /// The check warns; it refuses no Run.
    Degraded {
        /// What was found.
        reason: String,
        /// The exact text that tells the operator what to do.
        fix: String,
    },
    /// The check failed; no jailed Run may start on this host.
    Missing {
        /// What failed.
        reason: String,
        /// The exact text that tells the operator how to repair it.
        fix: String,
    },
}

/// What a [`WorkFolder`] is to a Run, for the texts that name it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FolderKind {
    /// The folder of a repository that holds its Task worktrees.
    Repository,
    /// The repository's git folder.
    GitFolder,
    /// The hub home, which holds the private home of each Run.
    DataFolder,
    /// The folder of `eawfd`, in place of a hub home on the same drive that
    /// does not exist yet.
    StandIn,
}

impl FolderKind {
    /// Returns what an operator moves to put the folder on another drive.
    const fn moved(self) -> &'static str {
        match self {
            Self::Repository => "the repository",
            Self::GitFolder => "the repository's git folder",
            Self::DataFolder | Self::StandIn => "eawf's data folder",
        }
    }
}

impl fmt::Display for FolderKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Repository => "the repository folder",
            Self::GitFolder => "the repository's git folder",
            Self::DataFolder => "eawf's data folder",
            Self::StandIn => "the folder of eawfd, on the drive of eawf's data folder,",
        })
    }
}

/// A folder a Run works in, which the backend probe resolves in a container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkFolder {
    kind: FolderKind,
    path: PolicyPath,
}

impl WorkFolder {
    /// Returns the letter of the drive the folder is on, in upper case.
    #[must_use]
    pub fn drive(&self) -> char {
        drive_of(self.path.as_str())
    }
}

/// Returns the drive letter that starts `path`, in upper case; `C` for an
/// empty one.
fn drive_of(path: &str) -> char {
    path.chars().next().unwrap_or('C').to_ascii_uppercase()
}

/// Returns the folders of `repo` a Run works in, unresolved: the one its
/// Task worktrees lie in, which may be a junction to another drive, or the
/// one it is made in, and the git folder.
#[must_use]
pub fn repo_folders(repo: &Repo) -> Vec<(FolderKind, PathBuf)> {
    let git = repo.main_root.join(".git");
    // A submodule and a separate git folder leave a file that names it.
    let git = match fs::read_to_string(&git) {
        Ok(text) => repo
            .main_root
            .join(text.trim_start_matches("gitdir:").trim()),
        Err(_) => git,
    };
    let (config, tree) = (repo.config(), repo.worktree("any"));
    let trees = tree
        .parent()
        .filter(|trees| trees.is_dir())
        .or_else(|| config.parent());
    trees
        .map(|folder| (FolderKind::Repository, folder.to_path_buf()))
        .into_iter()
        .chain([(FolderKind::GitFolder, git)])
        .collect()
}

/// Returns one folder of `found`, whose links are resolved, for each drive
/// they are on, in the order of the drive letters: Windows hides a whole
/// drive or none of it.
///
/// # Errors
///
/// Returns the [`RequestError`] of a folder the container cannot be given,
/// such as one on a network path, or a drive root, which would open the
/// whole drive to it.
pub fn one_per_drive(
    found: impl IntoIterator<Item = (FolderKind, PathBuf)>,
) -> Result<Vec<WorkFolder>, RequestError> {
    let mut drives = BTreeMap::new();
    for (kind, path) in found {
        let path = PolicyPath::from_host(&path)?;
        let folder = WorkFolder { kind, path };
        drives.entry(folder.drive()).or_insert(folder);
    }
    Ok(drives.into_values().collect())
}

/// How the program of a probe container ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exited {
    /// Its exit status.
    pub code: i32,
    /// What it wrote to its error output.
    pub stderr: String,
}

impl Exited {
    /// Returns the last line of the error output without the program's
    /// name; `None` when there is none.
    fn cause(&self) -> Option<&str> {
        let line = self.stderr.lines().rfind(|line| !line.trim().is_empty())?;
        Some(line.trim().trim_start_matches("eawfd: "))
    }

    /// Whether the error is the one Windows gives for a drive it hides from
    /// a container: access denied. A program that names no error counts too,
    /// as [`PATH_HIDDEN`] then says all there is.
    fn hides_the_drive(&self) -> bool {
        self.cause()
            .is_none_or(|cause| cause.ends_with("(os error 5)"))
    }
}

/// What the MXC SDK reports on this machine. The Windows caller answers
/// through the SDK; a test answers with a stub.
pub trait MxcProbe {
    /// Returns the Windows build number, for the failure text only.
    fn build(&self) -> String;

    /// Returns the SDK's `baseContainerApiPresent` flag.
    fn base_container_api_present(&self) -> bool;

    /// Returns the letter of the drive Windows is on.
    fn system_drive(&self) -> char;

    /// Starts one ProcessContainer running `command_line` under `ui` in the
    /// first folder of `readonly`, which are its only granted ones, with no
    /// network and none of the hub's variables beyond what a Windows program
    /// needs to start, and returns how it ended.
    ///
    /// # Errors
    ///
    /// Returns the error text when no container starts, or when it ends
    /// without an exit status, as at a timeout.
    fn run_container(
        &self,
        command_line: &str,
        readonly: &[&str],
        ui: &UiPolicy,
    ) -> Result<Exited, String>;
}

/// Runs the `jail.backend` probe through `probe`: `baseContainerApiPresent`
/// is `true` and, for each folder of `folders`, one container runs the hub
/// binary `eawfd` with [`PATH_CHECK`] under [`UI_POLICY`] to exit 0, reading
/// `eawfd`'s folder and that one. With no folder one container proves the
/// start alone. The build number decides nothing, because a numeric floor
/// accepts builds whose ProcessContainer cannot run the jail.
///
/// Returns [`CheckStatus::Ok`] when every step passes, else
/// [`CheckStatus::Missing`] naming the first failing step, its Windows error
/// and the build. For a drive the container hides ([`PATH_HIDDEN`]) the fix
/// is the cumulative update on the system drive, and on another drive to
/// leave it or Windows 11 26H2. No container starts when the API is absent.
#[must_use]
pub fn backend_status(
    probe: &impl MxcProbe,
    eawfd: &PolicyPath,
    folders: &[WorkFolder],
) -> CheckStatus {
    if !probe.base_container_api_present() {
        return missing(
            probe,
            "the MXC probe step baseContainerApiPresent is false",
            BUILD_FIX,
        );
    }
    if folders.is_empty() {
        return container_status(probe, eawfd, None);
    }
    folders
        .iter()
        .map(|folder| container_status(probe, eawfd, Some(folder)))
        .find(|status| *status != CheckStatus::Ok)
        .unwrap_or(CheckStatus::Ok)
}

/// The failing row of the probe step `step`, with the build of `probe`.
fn missing(probe: &impl MxcProbe, step: &str, fix: &str) -> CheckStatus {
    CheckStatus::Missing {
        reason: format!("{step} on Windows build {}", probe.build()),
        fix: fix.to_owned(),
    }
}

/// Runs one container of [`backend_status`], which resolves `folder`.
fn container_status(
    probe: &impl MxcProbe,
    eawfd: &PolicyPath,
    folder: Option<&WorkFolder>,
) -> CheckStatus {
    let program = eawfd.as_str();
    let mut readonly = vec![
        program
            .rsplit_once('\\')
            .map_or(program, |(folder, _)| folder),
    ];
    let mut args = vec![PATH_CHECK.to_owned()];
    if let Some(folder) = folder {
        readonly.push(folder.path.as_str());
        args.push(folder.path.as_str().to_owned());
    }
    let ran = match probe.run_container(&command_line(eawfd, &args), &readonly, &UI_POLICY) {
        Ok(ran) => ran,
        Err(error) => {
            return missing(
                probe,
                &format!("the MXC probe container eawfd {PATH_CHECK} did not run: {error}"),
                BUILD_FIX,
            );
        }
    };
    let cause = ran.cause().unwrap_or("it gave no error");
    match folder {
        _ if ran.code == 0 => CheckStatus::Ok,
        Some(folder) if ran.code == i32::from(PATH_HIDDEN) => {
            unresolved(probe, folder, cause, ran.hides_the_drive())
        }
        _ => missing(
            probe,
            &format!(
                "the MXC probe container eawfd {PATH_CHECK} exited {}: {cause}",
                ran.code
            ),
            BUILD_FIX,
        ),
    }
}

/// The failing row of a container that cannot resolve `folder` for the
/// Windows error `cause`; `hidden` when that error says the drive is hidden.
fn unresolved(
    probe: &impl MxcProbe,
    folder: &WorkFolder,
    cause: &str,
    hidden: bool,
) -> CheckStatus {
    let WorkFolder { kind, path } = folder;
    let (drive, system) = (folder.drive(), probe.system_drive());
    let failed = format!("the container cannot resolve {kind} {path} ({cause})");
    if !hidden {
        return missing(
            probe,
            &failed,
            "check that this folder exists and that you can open it, then run eawf doctor again",
        );
    }
    if drive == system {
        return missing(
            probe,
            &format!(
                "{failed}: it hides drive letters, so git, Node realpath and Rust canonicalize fail"
            ),
            PATH_FIX,
        );
    }
    missing(
        probe,
        &format!("{failed}: this Windows version hides drive {drive}: from jailed programs"),
        &format!(
            "move {} to the system drive {system}:, or update to Windows 11 26H2 with its latest cumulative update, then run eawf doctor again",
            kind.moved()
        ),
    )
}

/// Decides whether a jailed Run may start after a jail row read `status`:
/// a failing row refuses it, a warning refuses nothing.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`] with the row's reason and fix
/// when `status` is [`CheckStatus::Missing`].
pub fn admit(status: &CheckStatus) -> Result<(), LaunchError> {
    match status {
        CheckStatus::Ok | CheckStatus::Degraded { .. } => Ok(()),
        CheckStatus::Missing { reason, fix } => Err(LaunchError::JailUnavailable {
            backend: Backend::Mxc,
            reason: format!("{reason}; {fix}"),
        }),
    }
}

/// Classifies the `jail.user_env` row from the value names under
/// `HKCU\Environment`, which a jailed process can read. Only names are
/// given; a value never reaches this check.
///
/// Returns [`CheckStatus::Degraded`] naming, in the order given, every
/// name that holds a secret-looking part or ends in `_KEY` or `_PAT`,
/// ignoring case; [`CheckStatus::Ok`] when none does.
#[must_use]
pub fn user_env_status<'a>(names: impl IntoIterator<Item = &'a str>) -> CheckStatus {
    let flagged: Vec<&str> = names
        .into_iter()
        .filter(|name| looks_secret(name))
        .collect();
    if flagged.is_empty() {
        return CheckStatus::Ok;
    }
    CheckStatus::Degraded {
        reason: format!(
            "user-level variables {} are readable inside a Windows jail",
            flagged.join(", ")
        ),
        fix: r"move them out of HKCU\Environment or accept the disclosed limit".to_owned(),
    }
}

fn looks_secret(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    SECRET_PARTS.iter().any(|part| upper.contains(part))
        || SECRET_SUFFIXES.iter().any(|suffix| upper.ends_with(suffix))
}

/// The Smart App Control state, from the registry value
/// `VerifiedAndReputablePolicyState` under
/// `HKLM\SYSTEM\CurrentControlSet\Control\CI\Policy`: 0 off, 1 on,
/// 2 evaluation, and no value on a Windows release without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SmartAppControl {
    /// Unsigned programs run.
    Off,
    /// Windows blocks unsigned programs, eawf's among them.
    On,
    /// Windows may turn it on later.
    Evaluation,
    /// The state could not be read.
    Unknown,
}

/// Classifies the `windows.smart_app_control` row from `state`.
///
/// Returns [`CheckStatus::Missing`] when it is on, because the unsigned
/// eawf binaries cannot run then; [`CheckStatus::Degraded`] in evaluation
/// mode or when the state cannot be read; [`CheckStatus::Ok`] when off.
#[must_use]
pub fn smart_app_control_status(state: SmartAppControl) -> CheckStatus {
    let install = "see docs/install.md#windows".to_owned();
    match state {
        SmartAppControl::Off => CheckStatus::Ok,
        SmartAppControl::On => CheckStatus::Missing {
            reason: "Smart App Control is on. It blocks unsigned programs such as eawf.exe and allows no exception for one program. Eä binaries are unsigned in 0.1.0.".to_owned(),
            fix: install,
        },
        SmartAppControl::Evaluation => CheckStatus::Degraded {
            reason: "Smart App Control is in evaluation mode; if Windows turns it on, eawf.exe stops starting.".to_owned(),
            fix: install,
        },
        SmartAppControl::Unknown => CheckStatus::Degraded {
            reason: "Smart App Control state not checked".to_owned(),
            fix: "if Windows blocks eawf.exe, see docs/install.md#windows".to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;

    use eawf_layout::{Class, Repo};

    use super::{
        CheckStatus, Exited, FolderKind, MxcProbe, PATH_CHECK, PATH_HIDDEN, SmartAppControl,
        WorkFolder, admit, backend_status, one_per_drive, repo_folders, smart_app_control_status,
        user_env_status,
    };
    use crate::windows::request::{PolicyPath, RequestError, UI_POLICY, UiPolicy};
    use crate::{Backend, LaunchError};

    /// A probe answering from fixed values and recording each container
    /// it was asked to start.
    struct Stub {
        build: &'static str,
        api: bool,
        /// How each container ends that resolves no folder of `hidden`.
        container: Result<Exited, String>,
        /// The drive whose folders end a container with access denied.
        hidden: Option<char>,
        started: RefCell<Vec<(String, Vec<String>, UiPolicy)>>,
    }

    impl Stub {
        fn new(build: &'static str, api: bool, container: Result<Exited, String>) -> Self {
            Self {
                build,
                api,
                container,
                hidden: None,
                started: RefCell::new(Vec::new()),
            }
        }
    }

    impl MxcProbe for Stub {
        fn build(&self) -> String {
            self.build.to_owned()
        }

        fn base_container_api_present(&self) -> bool {
            self.api
        }

        fn system_drive(&self) -> char {
            'C'
        }

        fn run_container(
            &self,
            command_line: &str,
            readonly: &[&str],
            ui: &UiPolicy,
        ) -> Result<Exited, String> {
            let granted: Vec<String> = readonly.iter().map(|&path| path.to_owned()).collect();
            let hidden = granted
                .get(1)
                .is_some_and(|path| path.chars().next() == self.hidden);
            self.started
                .borrow_mut()
                .push((command_line.to_owned(), granted, *ui));
            if hidden {
                return exited(PATH_HIDDEN.into(), DENIED);
            }
            self.container.clone()
        }
    }

    /// What eawfd prints for a folder on a hidden drive.
    const DENIED: &str = "eawfd: Access is denied. (os error 5)\r\n";

    #[expect(clippy::unnecessary_wraps, reason = "the answer of a stub's container")]
    fn exited(code: i32, stderr: &str) -> Result<Exited, String> {
        Ok(Exited {
            code,
            stderr: stderr.to_owned(),
        })
    }

    /// The work folders at `paths`, one kind after the other.
    fn folders(paths: &[&str]) -> Result<Vec<WorkFolder>, RequestError> {
        let kinds = [
            FolderKind::Repository,
            FolderKind::GitFolder,
            FolderKind::DataFolder,
        ];
        one_per_drive(kinds.into_iter().zip(paths.iter().map(PathBuf::from)))
    }

    /// A build above every floor of the build table.
    const HIGH_BUILD: &str = "10.0.29999.9999";

    fn eawfd() -> Result<PolicyPath, RequestError> {
        PolicyPath::parse(r"C:\Program Files\eawf\eawfd.exe")
    }

    fn reason(status: &CheckStatus) -> &str {
        match status {
            CheckStatus::Ok => "",
            CheckStatus::Degraded { reason, .. } | CheckStatus::Missing { reason, .. } => reason,
        }
    }

    #[test]
    fn windows_backend_probe_fails_without_the_container_api_on_a_high_build()
    -> Result<(), RequestError> {
        let probe = Stub::new(HIGH_BUILD, false, exited(0, ""));
        let status = backend_status(&probe, &eawfd()?, &[]);
        assert!(matches!(status, CheckStatus::Missing { .. }), "{status:?}");
        assert!(
            reason(&status).contains("baseContainerApiPresent"),
            "{status:?}"
        );
        assert!(reason(&status).contains(HIGH_BUILD), "{status:?}");
        assert!(probe.started.borrow().is_empty());
        let refused = admit(&status);
        assert!(
            matches!(
                refused,
                Err(LaunchError::JailUnavailable {
                    backend: Backend::Mxc,
                    ..
                })
            ),
            "{refused:?}"
        );
        Ok(())
    }

    #[test]
    fn windows_backend_probe_refusal_names_the_step_and_the_build_table()
    -> Result<(), Box<dyn Error>> {
        let status = backend_status(&Stub::new(HIGH_BUILD, false, exited(0, "")), &eawfd()?, &[]);
        let Err(refused) = admit(&status) else {
            return Err("a failing backend row admitted a Run".into());
        };
        let text = refused.to_string();
        assert!(text.starts_with("jail_unavailable: "), "{text}");
        assert!(text.contains("baseContainerApiPresent"), "{text}");
        assert!(text.contains("26100.9278"), "{text}");
        assert!(text.contains("26300.9550"), "{text}");
        Ok(())
    }

    #[test]
    fn windows_backend_probe_never_passes_on_the_build_number_alone() -> Result<(), RequestError> {
        let one = folders(&[r"C:\ABC\.ea"])?;
        for (container, cause, folders) in [
            (
                exited(1, "eawfd: no\n\n"),
                "exited 1: no on",
                one.as_slice(),
            ),
            (exited(64, ""), "exited 64: it gave no error", &[]),
            (
                Err("UnsupportedContainment".to_owned()),
                "UnsupportedContainment",
                &one,
            ),
        ] {
            let status =
                backend_status(&Stub::new(HIGH_BUILD, true, container), &eawfd()?, folders);
            assert!(reason(&status).contains(cause), "{status:?}");
            assert!(matches!(status, CheckStatus::Missing { .. }), "{status:?}");
            assert!(reason(&status).contains(PATH_CHECK), "{status:?}");
            assert!(!reason(&status).contains("drive letters"), "{status:?}");
            assert!(admit(&status).is_err());
        }
        Ok(())
    }

    #[test]
    fn windows_backend_probe_names_the_cumulative_update_for_a_hidden_system_drive()
    -> Result<(), Box<dyn Error>> {
        for stderr in [DENIED, ""] {
            let probe = Stub::new(HIGH_BUILD, true, exited(PATH_HIDDEN.into(), stderr));
            let status = backend_status(&probe, &eawfd()?, &folders(&[r"c:\ABC\.ea"])?);
            let Err(refused) = admit(&status) else {
                return Err("a container hiding drive letters admitted a Run".into());
            };
            let text = refused.to_string();
            assert!(text.starts_with("jail_unavailable: "), "{text}");
            for part in ["hides drive letters", "git", "KB5135566", HIGH_BUILD] {
                assert!(text.contains(part), "{part}: {text}");
            }
            assert_eq!(
                text.contains("Access is denied. (os error 5)"),
                !stderr.is_empty(),
                "{text}"
            );
            assert!(!text.contains("26100.9278"), "{text}");
            assert!(!text.contains("26H2"), "{text}");
        }
        Ok(())
    }

    #[test]
    fn windows_backend_probe_refuses_the_one_hidden_drive_of_two() -> Result<(), Box<dyn Error>> {
        for (paths, named, moved) in [
            (
                [r"D:\ABC\.ea", r"D:\ABC\.git", r"C:\hub"],
                r"the repository folder D:\ABC\.ea",
                "move the repository to the system drive C:",
            ),
            (
                [r"C:\ABC\.ea", r"D:\ABC.git", r"C:\hub"],
                r"the repository's git folder D:\ABC.git",
                "move the repository's git folder to the system drive C:",
            ),
            (
                [r"C:\ABC\.ea", r"C:\ABC\.git", r"d:\hub"],
                r"eawf's data folder d:\hub",
                "move eawf's data folder to the system drive C:",
            ),
        ] {
            let mut probe = Stub::new(HIGH_BUILD, true, exited(0, ""));
            probe.hidden = paths
                .iter()
                .find(|path| !path.starts_with('C'))
                .and_then(|path| path.chars().next());
            let status = backend_status(&probe, &eawfd()?, &folders(&paths)?);
            let Err(refused) = admit(&status) else {
                return Err("a hidden drive admitted a Run".into());
            };
            let text = refused.to_string();
            for part in [
                named,
                moved,
                "Access is denied. (os error 5)",
                "this Windows version hides drive D: from jailed programs",
                "update to Windows 11 26H2",
            ] {
                assert!(text.contains(part), "{part}: {text}");
            }
            for part in ["KB5135566", "24H2"] {
                assert!(!text.contains(part), "{part}: {text}");
            }
            assert_eq!(probe.started.borrow().len(), 2, "one container a drive");
        }
        Ok(())
    }

    #[test]
    fn windows_backend_probe_blames_no_drive_for_another_windows_error()
    -> Result<(), Box<dyn Error>> {
        let error = "eawfd: The system cannot find the path specified. (os error 3)";
        for path in [r"C:\ABC\.ea", r"D:\ABC\.ea"] {
            let probe = Stub::new(HIGH_BUILD, true, exited(PATH_HIDDEN.into(), error));
            let status = backend_status(&probe, &eawfd()?, &folders(&[path])?);
            let text = admit(&status).err().ok_or("admitted")?.to_string();
            assert!(text.contains("(os error 3)"), "{text}");
            assert!(text.contains(path), "{text}");
            for part in ["hides", "KB5135566", "26H2"] {
                assert!(!text.contains(part), "{part}: {text}");
            }
        }
        Ok(())
    }

    #[test]
    fn windows_backend_probe_passes_when_a_container_resolves_a_folder_of_each_drive()
    -> Result<(), RequestError> {
        for build in ["10.0.26100.9278", "10.0.20348.1"] {
            let probe = Stub::new(build, true, exited(0, ""));
            let folders = folders(&[r"D:\A B\.ea", r"D:\A B\.git", r"C:\hub"])?;
            let status = backend_status(&probe, &eawfd()?, &folders);
            assert_eq!(status, CheckStatus::Ok);
            assert!(admit(&status).is_ok());
            let eawfd = r"C:\Program Files\eawf";
            assert_eq!(
                *probe.started.borrow(),
                [
                    (
                        r#""C:\Program Files\eawf\eawfd.exe" --path-check C:\hub"#.to_owned(),
                        vec![eawfd.to_owned(), r"C:\hub".to_owned()],
                        UI_POLICY
                    ),
                    (
                        r#""C:\Program Files\eawf\eawfd.exe" --path-check "D:\A B\.ea""#.to_owned(),
                        vec![eawfd.to_owned(), r"D:\A B\.ea".to_owned()],
                        UI_POLICY
                    ),
                ]
            );
        }
        Ok(())
    }

    #[test]
    fn windows_backend_probe_without_a_folder_starts_one_container() -> Result<(), RequestError> {
        let probe = Stub::new(HIGH_BUILD, true, exited(0, ""));
        assert_eq!(backend_status(&probe, &eawfd()?, &[]), CheckStatus::Ok);
        assert_eq!(
            *probe.started.borrow(),
            [(
                r#""C:\Program Files\eawf\eawfd.exe" --path-check"#.to_owned(),
                vec![r"C:\Program Files\eawf".to_owned()],
                UI_POLICY
            )]
        );
        Ok(())
    }

    #[test]
    fn windows_backend_probe_is_given_no_drive_root_and_no_network_path() -> Result<(), RequestError>
    {
        assert_eq!(folders(&[])?, []);
        assert!(matches!(
            folders(&[r"D:\ABC\.ea", r"D:\ABC\.git", r"E:\"]),
            Err(RequestError::DriveRoot { .. })
        ));
        assert!(matches!(
            folders(&[r"\\server\share\ABC"]),
            Err(RequestError::NotFullyQualified { .. })
        ));
        Ok(())
    }

    #[test]
    fn repo_folders_name_the_worktrees_and_the_git_folder_a_git_file_points_to()
    -> Result<(), Box<dyn Error>> {
        let root = std::env::temp_dir().join(format!("eawf-git-file-{}", std::process::id()));
        fs::create_dir_all(&root)?;
        let repo = Repo {
            main_root: root.clone(),
            class: Class::Managed,
        };
        let git = |repo: &Repo| repo_folders(repo).pop();
        assert_eq!(git(&repo), Some((FolderKind::GitFolder, root.join(".git"))));
        let apart = root.join("apart");
        fs::write(root.join(".git"), format!("gitdir: {}\n", apart.display()))?;
        assert_eq!(git(&repo), Some((FolderKind::GitFolder, apart)));
        assert_eq!(
            repo_folders(&repo).first().map(|(_, path)| path.clone()),
            repo.config().parent().map(PathBuf::from)
        );
        let trees = repo.worktree("any").parent().map(PathBuf::from);
        fs::create_dir_all(trees.as_deref().ok_or("no parent")?)?;
        assert_eq!(
            repo_folders(&repo).first().map(|(_, path)| path.clone()),
            trees
        );
        fs::remove_dir_all(&root)?;
        Ok(())
    }

    #[test]
    fn windows_backend_probe_admits_a_run_past_a_warning_row() {
        let warning = CheckStatus::Degraded {
            reason: "r".to_owned(),
            fix: "f".to_owned(),
        };
        assert!(admit(&warning).is_ok());
    }

    #[test]
    fn windows_user_env_probe_flags_secret_looking_names_with_the_fix() {
        let status = user_env_status([
            "Path",
            "GH_TOKEN",
            "my_secret",
            "OneDrive",
            "DB_Password",
            "SMTP_PASSWD",
            "OPENAI_APIKEY",
            "STRIPE_API_KEY",
            "AWS_ACCESS_KEY_ID",
            "SSH_PRIVATE_KEY_FILE",
            "AZURE_CREDENTIALS",
            "OAUTH_CLIENT",
            "SIGNING_KEY",
            "GITHUB_PAT",
            "TEMP",
        ]);
        assert_eq!(
            status,
            CheckStatus::Degraded {
                reason: "user-level variables GH_TOKEN, my_secret, DB_Password, SMTP_PASSWD, \
                         OPENAI_APIKEY, STRIPE_API_KEY, AWS_ACCESS_KEY_ID, SSH_PRIVATE_KEY_FILE, \
                         AZURE_CREDENTIALS, OAUTH_CLIENT, SIGNING_KEY, GITHUB_PAT are readable \
                         inside a Windows jail"
                    .to_owned(),
                fix: r"move them out of HKCU\Environment or accept the disclosed limit".to_owned(),
            }
        );
    }

    #[test]
    fn windows_user_env_probe_reads_a_clean_fixture_as_ok() {
        let clean = [
            "Path",
            "TEMP",
            "TMP",
            "OneDrive",
            "KEYBOARD_LAYOUT",
            "PAT_HOME",
            "MY_KEYS",
            "EAWF_HOME",
        ];
        assert_eq!(user_env_status(clean), CheckStatus::Ok);
        assert_eq!(user_env_status([]), CheckStatus::Ok);
    }

    #[test]
    fn windows_user_env_probe_matches_a_bare_suffix_and_one_name() {
        assert!(matches!(
            user_env_status(["_key"]),
            CheckStatus::Degraded { .. }
        ));
        assert!(matches!(
            user_env_status(["token"]),
            CheckStatus::Degraded { .. }
        ));
        assert!(admit(&user_env_status(["GH_TOKEN"])).is_ok());
    }

    #[test]
    fn windows_user_env_probe_reads_smart_app_control_on_as_missing() {
        let on = smart_app_control_status(SmartAppControl::On);
        assert_eq!(
            on,
            CheckStatus::Missing {
                reason: "Smart App Control is on. It blocks unsigned programs such as eawf.exe \
                         and allows no exception for one program. Eä binaries are unsigned in \
                         0.1.0."
                    .to_owned(),
                fix: "see docs/install.md#windows".to_owned(),
            }
        );
        assert!(admit(&on).is_err());
    }

    #[test]
    fn windows_user_env_probe_reads_smart_app_control_off_ok_and_the_rest_degraded() {
        assert_eq!(
            smart_app_control_status(SmartAppControl::Off),
            CheckStatus::Ok
        );
        for state in [SmartAppControl::Evaluation, SmartAppControl::Unknown] {
            let status = smart_app_control_status(state);
            assert!(matches!(status, CheckStatus::Degraded { .. }), "{state:?}");
        }
    }
}
