//! The MXC container request a Run's policy renders to.
//!
//! Every path here is a string in Windows form, joined with `\` whatever
//! the build host, so the request a Windows hub sends is rendered and
//! tested on every platform.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::iter;
use std::path::{Path, PathBuf};

use eawf_layout::Repo;
use eawf_model::keys::RunKey;
use serde::Serialize;

use crate::credential::{Credential, Provider};
use crate::env::{HubEnv, RunEnv, jail_env};

/// The credential folders and files under the operator's profile the
/// container denies outright: unlisted paths are already invisible, but
/// whether ProcessContainer hides an unlisted path from reads is not
/// proven, so these stores stay denied by name.
const CREDENTIAL_DENIED: [&str; 8] = [
    ".aws",
    ".ssh",
    r".config\gh",
    ".kube",
    ".npmrc",
    ".pypirc",
    ".docker",
    ".gnupg",
];

/// The Windows PowerShell 5.1 folder, `$PSHOME`, relative to `SYSTEMROOT`.
const WINDOWS_POWERSHELL: &str = r"System32\WindowsPowerShell\v1.0";

/// The Windows folders after the tool folders on every Run's `PATH`,
/// relative to `SYSTEMROOT`; `cmd.exe` and Windows PowerShell live there.
const PATH_FLOOR: [&str; 3] = ["System32", "", WINDOWS_POWERSHELL];

/// Node resolves a main script by inspecting every folder up from the
/// drive root, which the container denies; with both flags and a
/// `package.json` beside the script it stops at the script's folder.
const NODE_OPTIONS: &str = "--preserve-symlinks --preserve-symlinks-main";

/// What Windows puts before a drive letter in a path whose links it
/// resolved, which no filesystem policy path may hold.
const VERBATIM: &str = r"\\?\";

/// The UI policy of every Run's container and of the backend probe's.
///
/// The GUI subsystem stays on, because with it off every program that
/// loads `user32.dll` fails to start, PowerShell, Node and git among them.
/// Each other field is written out with its denying value, so a changed
/// SDK default cannot open it.
pub const UI_POLICY: UiPolicy = UiPolicy {
    disable: false,
    isolation: "desktop",
    clipboard: "none",
    injection: false,
    desktop_system_control: false,
    system_settings: "none",
    ime: false,
};

/// A fully qualified Windows drive path below its drive root, such as
/// `C:\Profiles\ABC\work`. ProcessContainer refuses a filesystem policy path
/// in a relative, drive-relative or variable form, and a drive root would
/// grant or list a whole drive.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PolicyPath(String);

impl PolicyPath {
    /// Checks `path` where it enters the renderer: a drive letter, `:\`,
    /// then one or more components separated by `\`, none empty, `.` or
    /// `..`, and no `/`.
    ///
    /// # Errors
    ///
    /// Returns [`RequestError::DriveRoot`] for a bare drive root such as
    /// `C:\`, and [`RequestError::NotFullyQualified`] for any other path
    /// not of that form.
    pub fn parse(path: &str) -> Result<Self, RequestError> {
        let mut chars = path.chars();
        let drive = matches!(
            (chars.next(), chars.next(), chars.next()),
            (Some(letter), Some(':'), Some('\\')) if letter.is_ascii_alphabetic()
        );
        let rest = chars.as_str();
        if drive && rest.is_empty() {
            return Err(RequestError::DriveRoot {
                path: path.to_owned(),
            });
        }
        let components_ok = !rest.contains('/')
            && rest
                .split('\\')
                .all(|component| !matches!(component, "" | "." | ".."));
        if drive && components_ok {
            Ok(Self(path.to_owned()))
        } else {
            Err(RequestError::NotFullyQualified {
                path: path.to_owned(),
            })
        }
    }

    /// Returns the path as written.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns `rel`, a fixed relative path of this module, below this
    /// one.
    fn join(&self, rel: &str) -> Self {
        Self(format!("{}\\{rel}", self.0))
    }

    /// Returns `path`, as the hub or the operating system names it, as a
    /// policy path: with the `\\?\` that resolving links puts before a
    /// drive letter left off, each `/` written as `\` and no `\` at the
    /// end.
    ///
    /// # Errors
    ///
    /// Returns [`RequestError::NotUnicode`] when `path` is not Unicode, and
    /// the errors of [`PolicyPath::parse`], as for a network path.
    pub fn from_host(path: &Path) -> Result<Self, RequestError> {
        let text = path.to_str().ok_or_else(|| RequestError::NotUnicode {
            what: path.display().to_string(),
        })?;
        let mut native = text.replace('/', "\\");
        if let Some(drive) = native
            .strip_prefix(VERBATIM)
            .filter(|rest| rest.as_bytes().get(1) == Some(&b':'))
        {
            native = drive.to_owned();
        }
        let trimmed = native.trim_end_matches('\\');
        if trimmed.len() > "C:".len() {
            native.truncate(trimmed.len());
        }
        Self::parse(&native)
    }

    /// Returns the folder this path lies in; `None` for one directly on a
    /// drive.
    #[must_use]
    pub fn parent(&self) -> Option<Self> {
        let (folder, _) = self.0.rsplit_once('\\')?;
        Self::parse(folder).ok()
    }
}

/// Returns whether the Windows path `path` is `folder` or lies in it. Both
/// are compared as Windows compares names, by whole components in any
/// case, whether or not either is in the `\\?\` form; links are the
/// caller's to resolve. An empty `folder` holds nothing.
#[must_use]
pub fn holds(folder: &Path, path: &Path) -> bool {
    let components = |path: &Path| -> Vec<String> {
        let text = path.to_string_lossy().replace('/', "\\").to_lowercase();
        text.strip_prefix(VERBATIM)
            .unwrap_or(&text)
            .split('\\')
            .filter(|component| !component.is_empty())
            .map(str::to_owned)
            .collect()
    };
    let folder = components(folder);
    !folder.is_empty() && components(path).starts_with(&folder)
}

impl fmt::Display for PolicyPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A file or folder a host folder holds, as [`entries`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostEntry {
    /// Its full path.
    pub path: PolicyPath,
    /// Whether it is a folder.
    pub folder: bool,
}

/// Lists what the host folder `folder` holds; nothing for a folder that
/// does not exist. A link or junction is left out, as naming one in a
/// request would open or close the folder it leads to, and so is an entry
/// whose name no policy path can hold.
///
/// # Errors
///
/// Returns the I/O error of a folder that cannot be listed.
pub fn entries(folder: &PolicyPath) -> io::Result<Vec<HostEntry>> {
    let listed = match std::fs::read_dir(folder.as_str()) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        listed => listed?,
    };
    let mut found = Vec::new();
    for entry in listed {
        let entry = entry?;
        let kind = entry.file_type()?;
        if let (false, Ok(path)) = (kind.is_symlink(), PolicyPath::from_host(&entry.path())) {
            found.push(HostEntry {
                path,
                folder: kind.is_dir(),
            });
        }
    }
    Ok(found)
}

/// Why a Run's container request did not render; no container starts.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RequestError {
    /// A path is not a fully qualified Windows drive path.
    #[error("jail path {path} is not a fully qualified Windows drive path")]
    NotFullyQualified {
        /// The path as given.
        path: String,
    },
    /// A path names a whole drive.
    #[error("jail path {path} names a whole drive")]
    DriveRoot {
        /// The path as given.
        path: String,
    },
    /// A tool folder holds `;`, the `PATH` separator, so it cannot be put
    /// on the Run's `PATH`.
    #[error("tool folder {path} holds the PATH separator ;")]
    PathSeparator {
        /// The tool folder.
        path: String,
    },
    /// A path the request grants does not exist on the host, so
    /// ProcessContainer would refuse the whole request.
    #[error("jail path {path} does not exist")]
    Missing {
        /// The granted path.
        path: String,
    },
    /// A folder whose entries the request names cannot be listed.
    #[error("jail path {path} cannot be listed: {reason}")]
    Unlisted {
        /// The folder.
        path: String,
        /// The I/O error.
        reason: String,
    },
    /// A path the request denies lies in one it lets the Run write, where
    /// the Run could move or create it.
    #[error("jail path {denied} is denied, but lies in {writable}, which the Run may write")]
    DeniedInsideWritable {
        /// The denied path.
        denied: String,
        /// The writable path that holds it.
        writable: String,
    },
    /// A path the request denies does not exist, so the request cannot name
    /// it, and lies in one the Run reads: a file made there later would be
    /// open to the Run.
    #[error(
        "jail path {denied} is denied, but does not exist and lies in {readable}, which the Run may read"
    )]
    DeniedInsideReadable {
        /// The denied path.
        denied: String,
        /// The readable path that holds it.
        readable: String,
    },
    /// A program every Run needs is in no folder the Run may read.
    #[error(
        "no {program} was found through the hub's PATH in a folder of its own; install it, or put its folder on the PATH the hub starts with"
    )]
    ToolMissing {
        /// The program's file name.
        program: &'static str,
    },
    /// A credential store path, or the value of a variable the Run
    /// receives, is not valid Unicode, which the request's JSON needs.
    #[error("{what} is not valid Unicode")]
    NotUnicode {
        /// The path, or the name of the variable.
        what: String,
    },
}

/// The folder a Run works in, which is also its working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workspace {
    /// A Task or scratch worktree, with its own git admin entry, the one
    /// writable part of the shared git directory.
    Worktree {
        /// The worktree's folder.
        path: PolicyPath,
        /// `<main checkout>\.git\worktrees\<name>`.
        git_admin: PolicyPath,
    },
    /// A Task worktree with its git admin entry that the Run reads and never
    /// writes: a reviewer Run works beside the Run whose worktree it is.
    ReadOnlyWorktree {
        /// The worktree's folder.
        path: PolicyPath,
        /// `<main checkout>\.git\worktrees\<name>`.
        git_admin: PolicyPath,
    },
    /// The output folder of a skill-job Run with no worktree.
    Output(PolicyPath),
}

impl Workspace {
    fn path(&self) -> &PolicyPath {
        match self {
            Self::Worktree { path, .. }
            | Self::ReadOnlyWorktree { path, .. }
            | Self::Output(path) => path,
        }
    }
}

/// The folder of a Git for Windows install that holds git's programs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitBin {
    /// `mingw64\bin`, of the x86_64 build.
    Mingw64,
    /// `clangarm64\bin`, of the native Arm64 build, which has no
    /// `mingw64\bin`.
    ClangArm64,
}

impl GitBin {
    /// Returns the folder of the install at `git`: `clangarm64\bin` when
    /// `exists` finds it, else `mingw64\bin`.
    #[must_use]
    pub fn of(git: &PolicyPath, exists: impl Fn(&str) -> bool) -> Self {
        if exists(git.join(Self::ClangArm64.rel()).as_str()) {
            Self::ClangArm64
        } else {
            Self::Mingw64
        }
    }

    fn rel(self) -> &'static str {
        match self {
            Self::Mingw64 => r"mingw64\bin",
            Self::ClangArm64 => r"clangarm64\bin",
        }
    }
}

/// The program folders a Run reads, which eawf lists itself instead of
/// granting every `PATH` entry of the operator's environment. Git for
/// Windows contributes `cmd\` and its [`GitBin`] folder only: Git Bash
/// cannot start inside the container, so `bin\bash.exe` and `usr\bin\`
/// stay out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolList {
    /// The Node install folder, holding `node.exe`.
    pub node: PolicyPath,
    /// The Git for Windows install folder.
    pub git: PolicyPath,
    /// The install's folder of git's programs.
    pub git_bin: GitBin,
    /// The folder of the `claude.exe` the Run starts by itself; `None`
    /// when it starts none, or the one inside the worker SDK.
    pub claude: Option<PolicyPath>,
    /// The Codex package folder, when Codex is installed.
    pub codex: Option<PolicyPath>,
    /// The PowerShell 7 folder, when PowerShell 7 is installed.
    pub powershell: Option<PolicyPath>,
    /// The folders the worker program starts from, the worker SDK install
    /// every instance shares among them; read-only and not on `PATH`.
    pub worker: Vec<PolicyPath>,
}

impl ToolList {
    /// Finds the tools on `path`, the `PATH` the hub started with, for a
    /// Run that starts the `claude` of the folder `claude`, when it starts
    /// one, and reads the folders `worker`.
    ///
    /// `resolve` returns the path of an existing file or folder with its
    /// links resolved, else `None`; the folder a tool's links lead to is
    /// the one listed. An entry of `path` that is not a fully qualified
    /// path on a drive is skipped, and so is a tool whose folder is a drive
    /// root or holds `profile`, the operator's profile folder, as a tool
    /// folder is readable whole.
    ///
    /// # Errors
    ///
    /// Returns [`RequestError::ToolMissing`] naming `node.exe` or `git.exe`
    /// when `path` leads to none, or to a git outside an install of Git for
    /// Windows.
    pub fn find(
        path: &OsStr,
        profile: &Path,
        claude: Option<PolicyPath>,
        worker: &[PolicyPath],
        resolve: impl Fn(&str) -> Option<PathBuf>,
    ) -> Result<Self, RequestError> {
        let path = path.to_string_lossy();
        let entries: Vec<PolicyPath> = path
            .split(';')
            .filter_map(|entry| PolicyPath::from_host(Path::new(entry.trim_matches('"'))).ok())
            .collect();
        let grantable = |folder: &PolicyPath| !holds(Path::new(folder.as_str()), profile);
        let folders = |program: &str| -> Vec<PolicyPath> {
            entries
                .iter()
                .filter_map(|entry| resolve(entry.join(program).as_str()))
                .filter_map(|file| PolicyPath::from_host(&file).ok()?.parent())
                .collect()
        };
        let tool = |program: &str| folders(program).into_iter().find(grantable);
        // The folder of git.exe on PATH may be any of an install's three.
        let git = folders("git.exe").into_iter().find_map(|folder| {
            iter::successors(Some(folder), PolicyPath::parent).find(|install| {
                grantable(install) && resolve(install.join(r"cmd\git.exe").as_str()).is_some()
            })
        });
        let node = tool("node.exe").ok_or(RequestError::ToolMissing {
            program: "node.exe",
        })?;
        let git = git.ok_or(RequestError::ToolMissing { program: "git.exe" })?;
        Ok(Self {
            git_bin: GitBin::of(&git, |folder| resolve(folder).is_some()),
            node,
            git,
            claude,
            codex: tool("codex.exe"),
            powershell: tool("pwsh.exe"),
            worker: worker.to_vec(),
        })
    }

    /// Returns the folders put on the Run's `PATH`, in search order.
    fn path_folders(&self) -> Vec<PolicyPath> {
        let mut folders = vec![
            self.node.clone(),
            self.git.join("cmd"),
            self.git.join(self.git_bin.rel()),
        ];
        folders.extend(
            [&self.claude, &self.codex, &self.powershell]
                .into_iter()
                .flatten()
                .cloned(),
        );
        folders
    }
}

/// Everything one Run's container request is rendered from, each path as
/// the hub resolved it with every variable expanded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunContainer {
    /// The Run, named by `EAWF_RUN`.
    pub run: RunKey,
    /// The worker program: `node.exe` or `codex.exe`.
    pub program: PolicyPath,
    /// The worker's arguments, quoted into the command line.
    pub args: Vec<String>,
    /// The folder the Run works and starts in.
    pub workspace: Workspace,
    /// The Run's private home `<hub home>\runs\<PROJECT>-<RUN>\home`,
    /// which holds its profile, application data and git configuration.
    pub run_home: PolicyPath,
    /// The Run's private temporary folder
    /// `<hub home>\runs\<PROJECT>-<RUN>\tmp`.
    pub run_tmp: PolicyPath,
    /// The per-repository toolchain cache holding `cargo\`, `npm\` and
    /// `uv\`, writable.
    pub toolchain_cache: PolicyPath,
    /// The main checkout, whose own entries are readable, apart from its
    /// `.ea\` folder and its links.
    pub main_checkout: PolicyPath,
    /// The operator's profile folder, `%USERPROFILE%`, whose credential
    /// stores are denied.
    pub operator_profile: PolicyPath,
    /// The eawf user configuration folder `%APPDATA%\eawf`, denied.
    pub user_config: PolicyPath,
    /// The instance's hub home `%LOCALAPPDATA%\eawf\<instance>`, closed
    /// apart from the Run folders inside it.
    pub hub_home: PolicyPath,
    /// `%SYSTEMROOT%`, which ProcessContainer needs in the environment.
    pub system_root: PolicyPath,
    /// The machine's module folder of Windows PowerShell 5.1,
    /// `%ProgramFiles%\WindowsPowerShell\Modules`, when the host has it.
    /// Windows PowerShell searches it whatever `PSModulePath` says, and one
    /// module there whose access list leaves out app containers ends the
    /// search, so that no cmdlet is found.
    pub powershell_modules: Option<PolicyPath>,
    /// The program folders the Run reads.
    pub tools: ToolList,
    /// The provider credential: the Codex login file is granted read-only,
    /// the Claude token is in the environment alone.
    pub credential: Credential,
    /// The loopback port of the Run's egress proxy endpoint.
    pub proxy_port: u16,
}

/// The ProcessContainer request of one Run, in the SDK's field names.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContainerRequest {
    /// The worker process.
    pub process: Process,
    /// What the container reads and writes.
    pub filesystem: Filesystem,
    /// The proxy-only network policy.
    pub network: Network,
    /// The UI policy, always [`UI_POLICY`].
    pub ui: UiPolicy,
}

/// The `process` part of a [`ContainerRequest`].
///
/// `Debug` shows the names of the variables and no value, as the
/// environment holds the Run's token or API key.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Process {
    /// The program and its arguments, quoted as `CommandLineToArgvW`
    /// splits them.
    pub command_line: String,
    /// The working directory, the workspace.
    pub cwd: String,
    /// The whole environment; nothing of the hub's is inherited.
    pub env: BTreeMap<String, String>,
}

impl fmt::Debug for Process {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Process")
            .field("command_line", &self.command_line)
            .field("cwd", &self.cwd)
            .field("env", &self.env.keys())
            .finish()
    }
}

/// The `filesystem` part of a [`ContainerRequest`]; every other path is
/// invisible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Filesystem {
    /// The workspace, the Run folders and the toolchain cache.
    pub readwrite_paths: Vec<String>,
    /// The tool list, the Windows PowerShell folder, the main checkout, the
    /// worktree's git pointer files and a Codex Run's login file.
    pub readonly_paths: Vec<String>,
    /// The credential stores, the user configuration and the hub's
    /// storage, each apart from the paths granted above.
    pub denied_paths: Vec<String>,
    /// The read-only paths that are there only because the main checkout
    /// held them when it was listed. The Run starts without one that is
    /// gone since; the container is not told which they are.
    #[serde(skip)]
    pub checkout_entries: Vec<String>,
}

/// The `network` part of a [`ContainerRequest`]: egress is denied, and the
/// container's proxy setting names the Run's endpoint, which per-container
/// filtering leaves as the one way out.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Network {
    /// `{default: "deny"}`.
    pub egress: Direction,
    /// `{default: "allow", hostLoopback: "allow"}`, which the loopback
    /// route to the proxy needs.
    pub ingress: Ingress,
    /// The proxy the container's WinHTTP setting and proxy variables name.
    pub runtime_config: RuntimeConfig,
}

/// The egress direction of the [`Network`] policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Direction {
    /// `"allow"` or `"deny"`.
    pub default: &'static str,
}

/// The ingress direction of the [`Network`] policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Ingress {
    /// `"allow"` or `"deny"`.
    pub default: &'static str,
    /// `"allow"` or `"deny"`. The SDK refuses a proxy whose host is not
    /// named by `allowedProxyPeer` unless this is `"allow"`; the hub's
    /// proxy runs in the hub, which has no package or AppContainer
    /// identity to name, and the per-container filter still opens only
    /// the proxy port on loopback.
    pub host_loopback: &'static str,
}

/// The `runtimeConfig` of the [`Network`] policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RuntimeConfig {
    /// `http://127.0.0.1:<port>`.
    pub network_proxy: String,
}

/// The `ui` part of a [`ContainerRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiPolicy {
    /// Whether the GUI subsystem is off.
    pub disable: bool,
    /// The UI isolation mode.
    pub isolation: &'static str,
    /// Clipboard access: `"none"`.
    pub clipboard: &'static str,
    /// Whether the container may send input into other processes.
    pub injection: bool,
    /// Whether the container may create, switch or end desktops.
    pub desktop_system_control: bool,
    /// System settings access: `"none"`.
    pub system_settings: &'static str,
    /// Whether the container may use the input method editor.
    pub ime: bool,
}

impl ContainerRequest {
    /// Returns the request as this host can start it: ProcessContainer
    /// refuses a request naming a path that does not exist, so an entry of
    /// the main checkout that is gone and a denied path the host lacks are
    /// left out.
    ///
    /// A path is not opened by leaving out its denial, also when it comes
    /// back while the Run works: the container opens only what a request
    /// grants, the Run can create no denied path, since one inside a
    /// writable path is refused, and nothing readable holds one. An entry of
    /// the main checkout that holds a denied path the host lacks is left out
    /// with it, and any other readable path that does refuses the request.
    ///
    /// # Errors
    ///
    /// Returns [`RequestError::DeniedInsideWritable`] naming the first
    /// denied path that is a read-write path or lies in one, on this host
    /// or not, [`RequestError::Missing`] naming the first read-write or
    /// read-only path for which `exists` is `false`, apart from the entries
    /// of the main checkout, and [`RequestError::DeniedInsideReadable`]
    /// naming the first denied path the host lacks that lies in another
    /// read-only path.
    pub fn on_host(mut self, exists: impl Fn(&str) -> bool) -> Result<Self, RequestError> {
        let filesystem = &mut self.filesystem;
        let within = |folder: &str, path: &str| holds(Path::new(folder), Path::new(path));
        for denied in &filesystem.denied_paths {
            if let Some(writable) = filesystem
                .readwrite_paths
                .iter()
                .find(|writable| within(writable, denied))
            {
                return Err(RequestError::DeniedInsideWritable {
                    denied: denied.clone(),
                    writable: writable.clone(),
                });
            }
        }
        // Looked up once: a path that comes back meanwhile is judged absent
        // throughout, never granted and left undenied.
        let (denied, absent): (Vec<_>, Vec<_>) = std::mem::take(&mut filesystem.denied_paths)
            .into_iter()
            .partition(|path| exists(path));
        filesystem.denied_paths = denied;
        let entries = &filesystem.checkout_entries;
        filesystem.readonly_paths.retain(|path| {
            !entries.contains(path)
                || (exists(path) && !absent.iter().any(|denied| within(path, denied)))
        });
        // An entry left in was there just now and is not looked up again.
        if let Some(path) = filesystem
            .readwrite_paths
            .iter()
            .chain(&filesystem.readonly_paths)
            .find(|path| !entries.contains(path) && !exists(path))
        {
            return Err(RequestError::Missing { path: path.clone() });
        }
        for denied in absent {
            if let Some(readable) = filesystem
                .readonly_paths
                .iter()
                .find(|readable| within(readable, &denied))
            {
                return Err(RequestError::DeniedInsideReadable {
                    readable: readable.clone(),
                    denied,
                });
            }
        }
        Ok(self)
    }

    /// Denies the paths `denied` of an earlier request of the same Run too,
    /// so that a folder this request's listing missed stays denied.
    pub(super) fn deny_also(&mut self, denied: Vec<String>) {
        let own = &mut self.filesystem.denied_paths;
        for path in denied {
            if !own.iter().any(|known| known.eq_ignore_ascii_case(&path)) {
                own.push(path);
            }
        }
    }
}

impl RunContainer {
    /// Renders the Run's container request.
    ///
    /// `hub` is the hub's own environment, read through the jail's
    /// allow-list; the Windows rows are set on top of it: the per-Run
    /// profile (`USERPROFILE`, `HOME`, `APPDATA`, `LOCALAPPDATA`,
    /// `GIT_CONFIG_GLOBAL`), `TEMP` and `TMP`, `SYSTEMROOT`, `PATHEXT`,
    /// `PSModulePath` naming the Windows PowerShell module folder, the Node flags,
    /// the proxy variables naming the Run's endpoint and, for a Claude Run,
    /// `CLAUDE_CODE_USE_POWERSHELL_TOOL=1` and
    /// `CLAUDE_CODE_DISABLE_WINDOWS_SHELL_LAUNCHER=1`. `CLAUDE_CODE_GIT_BASH_PATH` is
    /// never set.
    ///
    /// `list` lists a host folder, as [`entries`] does. The folder `.ea`
    /// and the hub home hold the Run's own folders, and a program can look
    /// up the path of a folder only when no folder above it is denied by
    /// name: Claude Code refuses to read or write below one, and PowerShell
    /// does not start there. So neither is named: the container opens only
    /// what a request grants, the main checkout is granted entry by entry
    /// without `.ea`, and the folders of `.ea` that lead to no granted path
    /// are denied by name as well. An entry of either whose name ends in a
    /// dot or a space is not named. When a granted folder holds `.ea` or the
    /// hub home, that one is denied by name after all, as only that closes
    /// it.
    ///
    /// # Errors
    ///
    /// Returns [`RequestError::PathSeparator`] when a tool folder holds
    /// `;`, [`RequestError::Unlisted`] when the main checkout or its `.ea`
    /// folder cannot be listed, and [`RequestError::NotUnicode`] or the
    /// errors of [`PolicyPath::from_host`] when the credential store path or
    /// a passed variable cannot be written into the request.
    pub fn request(
        &self,
        hub: &HubEnv,
        list: impl Fn(&PolicyPath) -> io::Result<Vec<HostEntry>>,
    ) -> Result<ContainerRequest, RequestError> {
        let list = |folder: &PolicyPath| {
            let mut found = list(folder).map_err(|error| RequestError::Unlisted {
                path: folder.to_string(),
                reason: error.to_string(),
            })?;
            // Windows may read a name without the dots and spaces that end
            // it, so `.ea.` could open `.ea`, and denying `worktrees.` could
            // close `worktrees`.
            found.retain(|entry| !entry.path.0.ends_with(['.', ' ']));
            Ok(found)
        };
        let ea = self
            .main_checkout
            .join(Repo::EA_DIR_REL.trim_end_matches('/'));
        let tool_folders = self.tools.path_folders();
        let path = self.path_value(&tool_folders)?;
        let env = self.env(hub, &path)?;
        let workspace = self.workspace.path();
        let mut readwrite = match &self.workspace {
            Workspace::Worktree { path, git_admin } => vec![path.clone(), git_admin.clone()],
            Workspace::Output(path) => vec![path.clone()],
            Workspace::ReadOnlyWorktree { .. } => Vec::new(),
        };
        readwrite.extend([
            self.run_home.clone(),
            self.run_tmp.clone(),
            self.toolchain_cache.clone(),
        ]);
        let mut readonly = tool_folders;
        readonly.push(self.system_root.join(WINDOWS_POWERSHELL));
        readonly.extend(self.tools.worker.iter().cloned());
        let mut own: Vec<PolicyPath> = self.powershell_modules.iter().cloned().collect();
        if let Workspace::Worktree { path, git_admin } = &self.workspace {
            // The files that point git at its directories stay read-only,
            // so the Run cannot steer the git the hub runs on the worktree.
            own.extend([
                path.join(".git"),
                git_admin.join("commondir"),
                git_admin.join("gitdir"),
                git_admin.join("config.worktree"),
            ]);
        }
        if let Workspace::ReadOnlyWorktree { path, git_admin } = &self.workspace {
            own.extend([path.clone(), git_admin.clone()]);
        }
        if let Credential::Codex { file } = &self.credential {
            own.push(PolicyPath::from_host(file)?);
        }
        // An entry the Run needs for another reason too may not be left out.
        let entries: Vec<PolicyPath> = list(&self.main_checkout)?
            .into_iter()
            .map(|entry| entry.path)
            .filter(|path| !path.0.eq_ignore_ascii_case(&ea.0))
            .filter(|path| {
                !readonly
                    .iter()
                    .chain(&own)
                    .any(|needed| needed.0.to_lowercase() == path.0.to_lowercase())
            })
            .collect();
        readonly.extend(entries.iter().cloned());
        readonly.extend(own);
        // A worker program's folder may be a tool's folder too.
        let mut named = BTreeSet::new();
        readonly.retain(|path| named.insert(path.0.to_lowercase()));
        let mut denied: Vec<PolicyPath> = CREDENTIAL_DENIED
            .iter()
            .map(|rel| self.operator_profile.join(rel))
            .collect();
        denied.push(self.user_config.clone());
        let granted: Vec<&PolicyPath> = readwrite.iter().chain(&readonly).collect();
        let within = |folder: &PolicyPath, path: &PolicyPath| {
            holds(Path::new(folder.as_str()), Path::new(path.as_str()))
        };
        let opened = |closed: &PolicyPath| granted.iter().any(|path| within(path, closed));
        if opened(&ea) {
            denied.push(ea);
        } else {
            denied.extend(
                list(&ea)?
                    .into_iter()
                    .filter(|entry| entry.folder)
                    .map(|entry| entry.path)
                    .filter(|folder| !granted.iter().any(|path| within(folder, path))),
            );
        }
        if opened(&self.hub_home) {
            denied.push(self.hub_home.clone());
        }
        Ok(ContainerRequest {
            process: Process {
                command_line: command_line(&self.program, &self.args),
                cwd: workspace.to_string(),
                env,
            },
            filesystem: Filesystem {
                readwrite_paths: strings(readwrite),
                readonly_paths: strings(readonly),
                denied_paths: strings(denied),
                checkout_entries: strings(entries),
            },
            network: Network {
                egress: Direction { default: "deny" },
                ingress: Ingress {
                    default: "allow",
                    host_loopback: "allow",
                },
                runtime_config: RuntimeConfig {
                    network_proxy: self.proxy_url(),
                },
            },
            ui: UI_POLICY,
        })
    }

    /// Returns the Run's `PATH`: the tool folders, then the Windows floor.
    fn path_value(&self, tool_folders: &[PolicyPath]) -> Result<String, RequestError> {
        if let Some(folder) = tool_folders.iter().find(|folder| folder.0.contains(';')) {
            return Err(RequestError::PathSeparator {
                path: folder.to_string(),
            });
        }
        let floor = PATH_FLOOR.map(|rel| {
            if rel.is_empty() {
                self.system_root.clone()
            } else {
                self.system_root.join(rel)
            }
        });
        let entries: Vec<&str> = tool_folders
            .iter()
            .chain(&floor)
            .map(PolicyPath::as_str)
            .collect();
        Ok(entries.join(";"))
    }

    fn proxy_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.proxy_port)
    }

    /// Returns the Run's environment: the allow-list of every platform,
    /// then the Windows rows.
    fn env(&self, hub: &HubEnv, path: &str) -> Result<BTreeMap<String, String>, RequestError> {
        let home = &self.run_home;
        let tmp = &self.run_tmp;
        let cache = &self.toolchain_cache;
        let allowed = jail_env(
            hub,
            &RunEnv {
                run: &self.run,
                credential: &self.credential,
                home: Path::new(home.as_str()),
                tmp: Path::new(tmp.as_str()),
                path: OsStr::new(path),
                toolchain_cache: Path::new(cache.as_str()),
            },
        );
        let mut env = allowed
            .into_iter()
            .map(|(name, value)| Ok((utf8(name)?, utf8(value)?)))
            .collect::<Result<BTreeMap<_, _>, RequestError>>()?;
        let proxy = self.proxy_url();
        // The allow-list joins its folder values with the build host's
        // separator and names the Linux relay's proxy address; both are
        // set again here in Windows form.
        let windows: [(&str, String); 16] = [
            ("HTTPS_PROXY", proxy.clone()),
            ("HTTP_PROXY", proxy.clone()),
            ("ALL_PROXY", proxy),
            ("GIT_CONFIG_GLOBAL", home.join(".gitconfig").0),
            ("CARGO_HOME", cache.join("cargo").0),
            ("UV_CACHE_DIR", cache.join("uv").0),
            ("npm_config_cache", cache.join("npm").0),
            ("USERPROFILE", home.0.clone()),
            ("APPDATA", home.join(r"AppData\Roaming").0),
            ("LOCALAPPDATA", home.join(r"AppData\Local").0),
            ("TEMP", tmp.0.clone()),
            ("TMP", tmp.0.clone()),
            ("SYSTEMROOT", self.system_root.0.clone()),
            // Without it PowerShell starts no program by a name that
            // leaves out the extension, such as `git`.
            ("PATHEXT", ".COM;.EXE;.BAT;.CMD".to_owned()),
            // Without it Windows PowerShell builds its module path from
            // the registry, whose entries name variables the Run does not
            // set; PowerShell 7 puts its own module folders before it.
            (
                "PSModulePath",
                self.system_root.join(WINDOWS_POWERSHELL).join("Modules").0,
            ),
            ("NODE_OPTIONS", NODE_OPTIONS.to_owned()),
        ];
        env.extend(windows.map(|(name, value)| (name.to_owned(), value)));
        if self.credential.provider() == Some(Provider::Claude) {
            // Claude Code's Bash and Monitor tools need Git Bash, which
            // cannot start in the container; the PowerShell tool is the
            // shell instead.
            env.insert("CLAUDE_CODE_USE_POWERSHELL_TOOL".to_owned(), "1".to_owned());
            // The launcher Claude Code starts PowerShell through fails in
            // the container and ends every command, also one that passed,
            // with an error code of its own.
            env.insert(
                "CLAUDE_CODE_DISABLE_WINDOWS_SHELL_LAUNCHER".to_owned(),
                "1".to_owned(),
            );
        }
        Ok(env)
    }
}

fn utf8(text: OsString) -> Result<String, RequestError> {
    text.into_string().map_err(|text| RequestError::NotUnicode {
        what: text.to_string_lossy().into_owned(),
    })
}

fn strings(paths: Vec<PolicyPath>) -> Vec<String> {
    paths.into_iter().map(|path| path.0).collect()
}

/// Joins `program` and `args` into one command line that
/// `CommandLineToArgvW` splits back into the same arguments.
pub(super) fn command_line(program: &PolicyPath, args: &[String]) -> String {
    let mut line = String::new();
    for arg in iter::once(program.as_str()).chain(args.iter().map(String::as_str)) {
        if !line.is_empty() {
            line.push(' ');
        }
        push_quoted(&mut line, arg);
    }
    line
}

/// Appends `arg` to `line`, quoted when it is empty or holds a blank or a
/// quote. Inside quotes, backslashes count only before a quote or the
/// closing quote, where each is doubled.
fn push_quoted(line: &mut String, arg: &str) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        line.push_str(arg);
        return;
    }
    line.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                line.extend(iter::repeat_n('\\', backslashes * 2 + 1));
                line.push('"');
                backslashes = 0;
            }
            _ => {
                line.extend(iter::repeat_n('\\', backslashes));
                line.push(c);
                backslashes = 0;
            }
        }
    }
    line.extend(iter::repeat_n('\\', backslashes * 2));
    line.push('"');
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::path::{Path, PathBuf};

    use serde_json::{Value, json};

    use super::{
        ContainerRequest, GitBin, HostEntry, PolicyPath, RequestError, RunContainer, ToolList,
        UI_POLICY, Workspace, command_line, holds,
    };
    use crate::credential::{Credential, Provider, claude_plan};
    use crate::env::HubEnv;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const HUB: &str = r"C:\Profiles\ABC\AppData\Local\eawf\default";
    const RUN_DIR: &str = r"C:\Profiles\ABC\AppData\Local\eawf\default\runs\RUN-00000007";
    const MAIN: &str = r"C:\Profiles\ABC\src\demo";
    const WORKTREE: &str = r"C:\Profiles\ABC\src\demo-worktrees\demo-0001";
    const ADMIN: &str = r"C:\Profiles\ABC\src\demo\.git\worktrees\demo-0001";

    fn path(text: &str) -> Result<PolicyPath, RequestError> {
        PolicyPath::parse(text)
    }

    fn tools() -> Result<ToolList, RequestError> {
        Ok(ToolList {
            node: path(r"C:\Program Files\nodejs")?,
            git: path(r"C:\Program Files\Git")?,
            git_bin: GitBin::Mingw64,
            claude: Some(path(
                r"C:\Profiles\ABC\AppData\Local\eawf\sdk\claude\1.0.0\node_modules\claude",
            )?),
            codex: None,
            powershell: Some(path(r"C:\Program Files\PowerShell\7")?),
            worker: vec![path(
                r"C:\Profiles\ABC\AppData\Local\eawf\sdk\claude\1.0.0",
            )?],
        })
    }

    fn container(credential: Credential) -> Result<RunContainer, Box<dyn std::error::Error>> {
        Ok(RunContainer {
            run: "RUN-00000007".parse()?,
            program: path(r"C:\Program Files\nodejs\node.exe")?,
            args: vec![
                r"C:\Profiles\ABC\AppData\Local\eawf\sdk\claude\1.0.0\worker.mjs".to_owned(),
            ],
            workspace: Workspace::Worktree {
                path: path(WORKTREE)?,
                git_admin: path(r"C:\Profiles\ABC\src\demo\.git\worktrees\demo-0001")?,
            },
            run_home: path(&format!(r"{RUN_DIR}\home"))?,
            run_tmp: path(&format!(r"{RUN_DIR}\tmp"))?,
            toolchain_cache: path(
                r"C:\Profiles\ABC\AppData\Local\eawf\default\cache\toolchains\r1",
            )?,
            main_checkout: path(MAIN)?,
            operator_profile: path(r"C:\Profiles\ABC")?,
            user_config: path(r"C:\Profiles\ABC\AppData\Roaming\eawf")?,
            hub_home: path(HUB)?,
            system_root: path(r"C:\Windows")?,
            powershell_modules: None,
            tools: tools()?,
            credential,
            proxy_port: 49_731,
        })
    }

    /// A hub environment holding passed names, names that must never reach
    /// a Run and the Git Bash variable the PowerShell route forbids.
    fn hub() -> HubEnv {
        [
            ("TERM", "xterm"),
            ("LANG", "en_US.UTF-8"),
            ("ANTHROPIC_API_KEY", "parent"),
            ("GH_TOKEN", "parent"),
            (
                "CLAUDE_CODE_GIT_BASH_PATH",
                r"C:\Program Files\Git\bin\bash.exe",
            ),
            ("USERPROFILE", r"C:\Profiles\ABC"),
            ("APPDATA", r"C:\Profiles\ABC\AppData\Roaming"),
            ("Path", r"C:\Tools;C:\Program Files\Git\usr\bin"),
            ("HTTPS_PROXY", "http://corp:8080"),
        ]
        .into_iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect()
    }

    /// The host's folders: a main checkout with a file, a git directory, a
    /// source folder and `.ea`, spelled in another case and once with a dot
    /// and a space at its end, which holds a file and three folders, one
    /// again with a dot and one with a space at its end. No worktree of this
    /// module lies in that `.ea`.
    fn listed(folder: &PolicyPath) -> io::Result<Vec<HostEntry>> {
        let names: &[(&str, bool)] = if folder.as_str() == MAIN {
            &[
                (".git", true),
                (".EA", true),
                (".ea.", true),
                (".ea ", true),
                ("README.md", false),
                ("src", true),
            ]
        } else if folder.as_str() == format!(r"{MAIN}\.ea") {
            &[
                ("config.toml", false),
                ("state", true),
                ("worktrees", true),
                ("worktrees.", true),
                ("state ", true),
                ("local", true),
            ]
        } else {
            return Err(io::Error::other("not a folder the request lists"));
        };
        Ok(names
            .iter()
            .map(|(name, is_folder)| HostEntry {
                path: folder.join(name),
                folder: *is_folder,
            })
            .collect())
    }

    fn render(credential: Credential) -> Result<ContainerRequest, Box<dyn std::error::Error>> {
        Ok(container(credential)?.request(&hub(), listed)?)
    }

    fn env(request: &ContainerRequest, name: &str) -> Option<String> {
        request.process.env.get(name).cloned()
    }

    /// The environment variables whose values are folders or files.
    const PATH_VARIABLES: [&str; 14] = [
        "HOME",
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "TEMP",
        "TMP",
        "TMPDIR",
        "GIT_CONFIG_GLOBAL",
        "CLAUDE_CONFIG_DIR",
        "CARGO_HOME",
        "UV_CACHE_DIR",
        "npm_config_cache",
        "SYSTEMROOT",
        "PSModulePath",
    ];

    const PROFILE: &str = r"C:\Profiles\ABC";
    const NODE_EXE: &str = r"C:\Program Files\nodejs\node.exe";
    const GIT_EXE: &str = r"C:\Program Files\Git\cmd\git.exe";
    const PWSH_EXE: &str = r"C:\Program Files\PowerShell\7\pwsh.exe";
    const CODEX_EXE: &str = r"D:\codex\codex.exe";
    const CLAUDE_DIR: &str = r"C:\Profiles\ABC\.local\bin";

    /// The tool list of `path` on a host that has the files `present`,
    /// none of them reached through a link.
    fn find(path: &str, present: &[&str]) -> Result<ToolList, RequestError> {
        let claude = PolicyPath::parse(CLAUDE_DIR)?;
        let worker = [PolicyPath::parse(r"C:\app\worker")?];
        ToolList::find(
            OsStr::new(path),
            Path::new(PROFILE),
            Some(claude),
            &worker,
            |file| {
                present
                    .iter()
                    .any(|known| known.eq_ignore_ascii_case(file))
                    .then(|| PathBuf::from(file))
            },
        )
    }

    fn missing(program: &'static str) -> Result<ToolList, RequestError> {
        Err(RequestError::ToolMissing { program })
    }

    #[test]
    fn windows_tool_list_finds_the_tools_on_the_hub_path() -> TestResult {
        let path = [
            r"C:\Windows\System32",
            r"C:\Program Files\nodejs",
            r"C:\Program Files\Git\cmd",
            r"C:\Program Files\PowerShell\7",
            r"D:\codex",
        ]
        .join(";");
        let present = [NODE_EXE, GIT_EXE, PWSH_EXE, CODEX_EXE];
        assert_eq!(
            find(&path, &present)?,
            ToolList {
                node: PolicyPath::parse(r"C:\Program Files\nodejs")?,
                git: PolicyPath::parse(r"C:\Program Files\Git")?,
                git_bin: GitBin::Mingw64,
                claude: Some(PolicyPath::parse(CLAUDE_DIR)?),
                codex: Some(PolicyPath::parse(r"D:\codex")?),
                powershell: Some(PolicyPath::parse(r"C:\Program Files\PowerShell\7")?),
                worker: vec![PolicyPath::parse(r"C:\app\worker")?],
            }
        );
        let error = find(&path, &present[1..]);
        assert_eq!(error, missing("node.exe"));
        assert!(error.is_err_and(|error| error.to_string().contains("node.exe")));
        let error = find(&path, &[NODE_EXE, PWSH_EXE, CODEX_EXE]);
        assert_eq!(error, missing("git.exe"));
        assert!(error.is_err_and(|error| error.to_string().contains("git.exe")));
        assert_eq!(find("", &present), missing("node.exe"));
        Ok(())
    }

    #[test]
    fn windows_tool_list_leaves_out_the_optional_tools_the_path_lacks() -> TestResult {
        let path = r"C:\Program Files\nodejs;C:\Program Files\Git\cmd";
        let tools = find(path, &[NODE_EXE, GIT_EXE, PWSH_EXE, CODEX_EXE])?;
        assert_eq!((tools.codex, tools.powershell), (None, None));
        Ok(())
    }

    #[test]
    fn windows_tool_list_finds_the_git_install_from_any_folder_inside_it() -> TestResult {
        let git = r"C:\Program Files\Git";
        for (folder, exe) in [
            (
                r"C:\Program Files\Git\bin",
                r"C:\Program Files\Git\bin\git.exe",
            ),
            (
                r"C:\Program Files\Git\clangarm64\bin",
                r"C:\Program Files\Git\clangarm64\bin\git.exe",
            ),
        ] {
            let path = format!(r"C:\shims;{folder};C:\Program Files\nodejs");
            let arm64 = r"C:\Program Files\Git\clangarm64\bin";
            let tools = find(&path, &[r"C:\shims\git.exe", exe, GIT_EXE, NODE_EXE, arm64])?;
            assert_eq!(tools.git.as_str(), git, "{folder}");
            assert_eq!(tools.git_bin, GitBin::ClangArm64);
        }
        let only_a_shim = find(
            r"C:\shims;C:\Program Files\nodejs",
            &[r"C:\shims\git.exe", NODE_EXE],
        );
        assert_eq!(only_a_shim, missing("git.exe"));
        Ok(())
    }

    #[test]
    fn windows_tool_list_reads_quoted_entries_and_skips_the_ones_it_cannot_grant() -> TestResult {
        let path = concat!(
            r#";.;tools;\\server\tools;C:\;C:\Profiles;c:\profiles\abc\;"#,
            r#""C:\Program Files\nodejs\";C:/Program Files/Git/cmd/"#,
        );
        let tools = find(
            path,
            &[
                r"node.exe",
                r"tools\node.exe",
                r"\\server\tools\node.exe",
                r"C:\node.exe",
                r"C:\Profiles\node.exe",
                r"C:\Profiles\ABC\node.exe",
                NODE_EXE,
                GIT_EXE,
            ],
        )?;
        assert_eq!(tools.node.as_str(), r"C:\Program Files\nodejs");
        assert_eq!(tools.git.as_str(), r"C:\Program Files\Git");
        Ok(())
    }

    #[test]
    fn windows_tool_list_names_the_folder_a_link_leads_to() -> TestResult {
        let tools = ToolList::find(
            OsStr::new(r"C:\Program Files\nodejs;C:\Program Files\Git\cmd"),
            Path::new(PROFILE),
            None,
            &[],
            |file| match file {
                NODE_EXE => Some(PathBuf::from(r"\\?\D:\nvm\v24.1.0\node.exe")),
                GIT_EXE => Some(PathBuf::from(GIT_EXE)),
                _ => None,
            },
        )?;
        assert_eq!(tools.node.as_str(), r"D:\nvm\v24.1.0");
        Ok(())
    }

    #[test]
    fn windows_request_path_from_the_host_loses_its_verbatim_prefix_and_slashes() -> TestResult {
        for text in [
            r"C:\Profiles\ABC",
            r"\\?\C:\Profiles\ABC",
            "C:/Profiles/ABC",
            r"C:\Profiles/ABC\",
        ] {
            assert_eq!(
                PolicyPath::from_host(Path::new(text))?.as_str(),
                r"C:\Profiles\ABC",
                "{text}"
            );
        }
        for text in [r"\\?\C:\", r"C:\", "C:/"] {
            let refused = PolicyPath::from_host(Path::new(text));
            assert!(
                matches!(refused, Err(RequestError::DriveRoot { .. })),
                "{text}: {refused:?}"
            );
        }
        for text in [
            "",
            r"\\?\UNC\server\share\work",
            r"\\localhost\c$\work",
            r"\\.\C:\work",
            r"work\ABC",
            r"C:\Profiles\..\ABC",
        ] {
            let refused = PolicyPath::from_host(Path::new(text));
            assert!(
                matches!(refused, Err(RequestError::NotFullyQualified { .. })),
                "{text}: {refused:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn windows_request_holds_compares_whole_folder_names_in_any_case_and_form() {
        for (folder, path) in [
            (r"C:\Profiles\ABC", r"C:\Profiles\ABC"),
            (r"c:\profiles\abc", r"C:\Profiles\ABC\work"),
            (r"C:\", r"c:\Profiles"),
            (r"\\?\C:\Profiles", r"C:\Profiles\ABC"),
            (r"C:/Profiles/", r"\\?\C:\PROFILES\ABC"),
            (r"C:\Pröfiles", r"C:\PRÖFILES\ABC"),
        ] {
            assert!(holds(Path::new(folder), Path::new(path)), "{folder} {path}");
        }
        for (folder, path) in [
            (r"C:\Profiles\ABC", r"C:\Profiles"),
            (r"C:\Profiles\AB", r"C:\Profiles\ABC"),
            (r"D:\", r"C:\Profiles"),
            ("", r"C:\Profiles"),
        ] {
            assert!(
                !holds(Path::new(folder), Path::new(path)),
                "{folder} {path}"
            );
        }
    }

    #[test]
    fn windows_request_refuses_a_denied_path_inside_a_writable_one() -> TestResult {
        let denied = format!(r"{MAIN}\.ea");
        for writable in [MAIN.to_ascii_lowercase(), denied.clone()] {
            let mut container = container(claude_plan())?;
            container.workspace = Workspace::Output(path(&writable)?);
            let request = container.request(&hub(), listed)?;
            // A denied path the host lacks is refused too: the Run could
            // create it.
            for exists in [true, false] {
                let refused = request.clone().on_host(|path| {
                    exists || !path.eq_ignore_ascii_case(&denied) || path == writable
                });
                assert_eq!(
                    refused,
                    Err(RequestError::DeniedInsideWritable {
                        denied: denied.clone(),
                        writable: writable.clone(),
                    })
                );
            }
        }
        assert!(render(claude_plan())?.on_host(|_| true).is_ok());
        Ok(())
    }

    #[test]
    fn windows_request_render_names_each_read_only_folder_once() -> TestResult {
        let mut container = container(claude_plan())?;
        container.tools.worker = vec![
            path(r"c:\program files\nodejs")?,
            path(r"C:\app\worker")?,
            path(r"C:\app\worker")?,
        ];
        let readonly = container.request(&hub(), listed)?.filesystem.readonly_paths;
        let named = |folder: &str| {
            readonly
                .iter()
                .filter(|path| path.eq_ignore_ascii_case(folder))
                .count()
        };
        assert_eq!(named(r"C:\Program Files\nodejs"), 1, "{readonly:?}");
        assert_eq!(named(r"C:\app\worker"), 1, "{readonly:?}");
        Ok(())
    }

    #[test]
    fn windows_request_render_grants_a_login_file_the_hub_joined_with_a_slash() -> TestResult {
        let request = render(Credential::Codex {
            file: PathBuf::from(r"C:\Profiles\ABC\.codex/auth.json"),
        })?;
        assert_eq!(
            request.filesystem.readonly_paths.last().map(String::as_str),
            Some(r"C:\Profiles\ABC\.codex\auth.json")
        );
        Ok(())
    }

    #[test]
    fn no_credential_request_lists_no_store_and_passes_no_provider_variable() -> TestResult {
        let mut hub = hub();
        for name in ["CLAUDE_CODE_OAUTH_TOKEN", "OPENAI_API_KEY"] {
            hub.insert(OsString::from(name), OsString::from("parent"));
        }
        let request = container(Credential::None)?.request(&hub, listed)?;
        let filesystem = &request.filesystem;
        for path in filesystem
            .readonly_paths
            .iter()
            .chain(&filesystem.readwrite_paths)
        {
            assert!(
                !path.ends_with(".credentials.json") && !path.ends_with("auth.json"),
                "{path}"
            );
        }
        for name in request.process.env.keys() {
            for family in ["CLAUDE_", "ANTHROPIC_", "OPENAI_", "CODEX_"] {
                assert!(!name.starts_with(family), "{name}");
            }
        }
        Ok(())
    }

    #[test]
    fn windows_request_opens_neither_the_gate_home_nor_its_socket() -> TestResult {
        let filesystem = render(claude_plan())?.filesystem;
        let lies_in = |path: &str, folder: &str| {
            path.strip_prefix(folder)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
        };
        for gate in ["gate-home", "gate-proxy.sock"] {
            let gate = format!(r"{RUN_DIR}\{gate}");
            assert!(
                !filesystem
                    .readwrite_paths
                    .iter()
                    .chain(&filesystem.readonly_paths)
                    .any(|folder| lies_in(&gate, folder)),
                "{gate}"
            );
        }
        Ok(())
    }

    #[test]
    fn windows_request_render_holds_only_fully_qualified_paths() -> TestResult {
        let request = render(claude_plan())?;
        let filesystem = &request.filesystem;
        let mut paths: Vec<&str> = filesystem
            .readwrite_paths
            .iter()
            .chain(&filesystem.readonly_paths)
            .chain(&filesystem.denied_paths)
            .map(String::as_str)
            .collect();
        paths.push(&request.process.cwd);
        let path_value = env(&request, "PATH").ok_or("no PATH")?;
        paths.extend(path_value.split(';'));
        let values: Vec<String> = PATH_VARIABLES
            .iter()
            .map(|name| env(&request, name).ok_or_else(|| format!("no {name}")))
            .collect::<Result<_, _>>()?;
        paths.extend(values.iter().map(String::as_str));
        for path in paths {
            PolicyPath::parse(path)?;
        }
        Ok(())
    }

    #[test]
    fn windows_request_render_keeps_the_gui_on_and_every_other_ui_field_denying() -> TestResult {
        let request = serde_json::to_value(render(claude_plan())?)?;
        assert_eq!(
            request["ui"],
            json!({
                "disable": false,
                "isolation": "desktop",
                "clipboard": "none",
                "injection": false,
                "desktopSystemControl": false,
                "systemSettings": "none",
                "ime": false,
            })
        );
        assert_eq!(render(Credential::ApiKey(Provider::Codex))?.ui, UI_POLICY);
        Ok(())
    }

    #[test]
    fn windows_request_render_grants_eawf_tool_list_without_git_bash() -> TestResult {
        let request = render(claude_plan())?;
        assert_eq!(
            request.filesystem.readonly_paths,
            [
                r"C:\Program Files\nodejs",
                r"C:\Program Files\Git\cmd",
                r"C:\Program Files\Git\mingw64\bin",
                r"C:\Profiles\ABC\AppData\Local\eawf\sdk\claude\1.0.0\node_modules\claude",
                r"C:\Program Files\PowerShell\7",
                r"C:\Windows\System32\WindowsPowerShell\v1.0",
                r"C:\Profiles\ABC\AppData\Local\eawf\sdk\claude\1.0.0",
                format!(r"{MAIN}\.git").as_str(),
                format!(r"{MAIN}\README.md").as_str(),
                format!(r"{MAIN}\src").as_str(),
                format!(r"{WORKTREE}\.git").as_str(),
                format!(r"{ADMIN}\commondir").as_str(),
                format!(r"{ADMIN}\gitdir").as_str(),
                format!(r"{ADMIN}\config.worktree").as_str(),
            ]
        );
        let path_value = env(&request, "PATH").ok_or("no PATH")?;
        for entry in request
            .filesystem
            .readonly_paths
            .iter()
            .map(String::as_str)
            .chain(path_value.split(';'))
        {
            let lower = entry.to_ascii_lowercase();
            assert!(!lower.ends_with("bash.exe"), "{entry}");
            assert!(!lower.contains(r"\usr\bin"), "{entry}");
            assert!(!lower.ends_with(r"\git\bin"), "{entry}");
        }
        Ok(())
    }

    #[test]
    fn windows_request_render_points_psmodulepath_at_the_windows_powershell_modules() -> TestResult
    {
        let request = render(claude_plan())?;
        assert_eq!(
            env(&request, "PSModulePath").as_deref(),
            Some(r"C:\Windows\System32\WindowsPowerShell\v1.0\Modules")
        );
        let mut container = container(Credential::ApiKey(Provider::Codex))?;
        container.system_root = path(r"D:\OS")?;
        let request = container.request(&HubEnv::new(), listed)?;
        assert_eq!(
            env(&request, "PSModulePath").as_deref(),
            Some(r"D:\OS\System32\WindowsPowerShell\v1.0\Modules")
        );
        Ok(())
    }

    #[test]
    fn windows_request_render_lets_a_shell_start_a_program_without_its_extension() -> TestResult {
        for credential in [claude_plan(), Credential::ApiKey(Provider::Codex)] {
            assert_eq!(
                env(&render(credential)?, "PATHEXT").as_deref(),
                Some(".COM;.EXE;.BAT;.CMD")
            );
        }
        Ok(())
    }

    #[test]
    fn windows_request_render_grants_the_windows_powershell_folder_read_only() -> TestResult {
        let mut container = container(claude_plan())?;
        container.system_root = path(r"D:\OS")?;
        let filesystem = container.request(&HubEnv::new(), listed)?.filesystem;
        let folder = r"D:\OS\System32\WindowsPowerShell\v1.0".to_owned();
        assert!(
            filesystem.readonly_paths.contains(&folder),
            "{filesystem:?}"
        );
        assert!(!filesystem.readwrite_paths.contains(&folder));
        Ok(())
    }

    #[test]
    fn windows_request_render_grants_the_machine_powershell_modules_read_only() -> TestResult {
        let folder = r"C:\Program Files\WindowsPowerShell\Modules";
        let mut container = container(claude_plan())?;
        let without = container.request(&HubEnv::new(), listed)?.filesystem;
        assert!(!without.readonly_paths.iter().any(|path| path == folder));

        container.powershell_modules = Some(path(folder)?);
        let filesystem = container.request(&HubEnv::new(), listed)?.filesystem;
        assert!(filesystem.readonly_paths.iter().any(|path| path == folder));
        assert_eq!(filesystem.readwrite_paths, without.readwrite_paths);
        assert_eq!(filesystem.denied_paths, without.denied_paths);
        Ok(())
    }

    #[test]
    fn windows_request_render_grants_the_arm64_git_programs_folder() -> TestResult {
        let mut container = container(claude_plan())?;
        container.tools.git_bin = GitBin::ClangArm64;
        let request = container.request(&HubEnv::new(), listed)?;
        let arm64 = r"C:\Program Files\Git\clangarm64\bin";
        assert_eq!(
            request.filesystem.readonly_paths.get(2).map(String::as_str),
            Some(arm64)
        );
        let path_value = env(&request, "PATH").ok_or("no PATH")?;
        assert_eq!(path_value.split(';').nth(2), Some(arm64));
        for entry in request
            .filesystem
            .readonly_paths
            .iter()
            .map(String::as_str)
            .chain(path_value.split(';'))
        {
            assert!(!entry.contains("mingw64"), "{entry}");
        }
        Ok(())
    }

    #[test]
    fn windows_request_git_bin_prefers_clangarm64_when_the_install_has_it() -> TestResult {
        let git = path(r"C:\Program Files\Git")?;
        let arm64 = r"C:\Program Files\Git\clangarm64\bin";
        let x64 = r"C:\Program Files\Git\mingw64\bin";
        assert_eq!(GitBin::of(&git, |path| path == arm64), GitBin::ClangArm64);
        assert_eq!(
            GitBin::of(&git, |path| path == arm64 || path == x64),
            GitBin::ClangArm64
        );
        assert_eq!(GitBin::of(&git, |path| path == x64), GitBin::Mingw64);
        assert_eq!(GitBin::of(&git, |_| false), GitBin::Mingw64);
        Ok(())
    }

    #[test]
    fn windows_request_render_puts_tool_folders_then_the_windows_floor_on_path() -> TestResult {
        let mut container = container(Credential::ApiKey(Provider::Codex))?;
        container.tools.claude = None;
        container.tools.powershell = None;
        container.tools.codex = Some(path(
            r"C:\Profiles\ABC\AppData\Roaming\npm\node_modules\@openai\codex",
        )?);
        let request = container.request(&HubEnv::new(), listed)?;
        assert_eq!(
            env(&request, "PATH").as_deref(),
            Some(concat!(
                r"C:\Program Files\nodejs;C:\Program Files\Git\cmd;",
                r"C:\Program Files\Git\mingw64\bin;",
                r"C:\Profiles\ABC\AppData\Roaming\npm\node_modules\@openai\codex;",
                r"C:\Windows\System32;C:\Windows;C:\Windows\System32\WindowsPowerShell\v1.0",
            ))
        );
        Ok(())
    }

    #[test]
    fn windows_request_render_never_enumerates_and_refuses_a_drive_root() -> TestResult {
        let request = serde_json::to_value(render(claude_plan())?)?;
        let Value::Object(filesystem) = &request["filesystem"] else {
            return Err("filesystem is not an object".into());
        };
        let keys: Vec<&str> = filesystem.keys().map(String::as_str).collect();
        assert_eq!(keys, ["deniedPaths", "readonlyPaths", "readwritePaths"]);
        for root in [r"C:\", r"d:\"] {
            assert_eq!(
                PolicyPath::parse(root),
                Err(RequestError::DriveRoot {
                    path: root.to_owned()
                })
            );
        }
        Ok(())
    }

    #[test]
    fn windows_request_render_refuses_a_path_not_fully_qualified() {
        for text in [
            "",
            "C:",
            r"C:Users\ABC",
            r"Users\ABC",
            r"\Users\ABC",
            r"%USERPROFILE%\work",
            "C:/Profiles/ABC",
            r"C:\Profiles/ABC",
            r"\\server\share\work",
            r"\\?\C:\work",
            r"C:\Profiles\..\ABC",
            r"C:\Profiles\.\ABC",
            r"C:\Profiles\\ABC",
            r"C:\Profiles\ABC\",
            r"1:\work",
        ] {
            assert_eq!(
                PolicyPath::parse(text),
                Err(RequestError::NotFullyQualified {
                    path: text.to_owned()
                }),
                "{text}"
            );
        }
    }

    #[test]
    fn windows_request_render_accepts_a_one_component_drive_path() -> Result<(), RequestError> {
        assert_eq!(PolicyPath::parse(r"z:\w")?.as_str(), r"z:\w");
        Ok(())
    }

    #[test]
    fn windows_request_render_sets_the_per_run_home() -> TestResult {
        let request = render(claude_plan())?;
        let home = format!(r"{RUN_DIR}\home");
        let tmp = format!(r"{RUN_DIR}\tmp");
        let expected = [
            ("USERPROFILE", home.clone()),
            ("HOME", home.clone()),
            ("CLAUDE_CONFIG_DIR", home.clone()),
            ("APPDATA", format!(r"{home}\AppData\Roaming")),
            ("LOCALAPPDATA", format!(r"{home}\AppData\Local")),
            ("GIT_CONFIG_GLOBAL", format!(r"{home}\.gitconfig")),
            ("TEMP", tmp.clone()),
            ("TMP", tmp.clone()),
            ("TMPDIR", tmp),
            ("SYSTEMROOT", r"C:\Windows".to_owned()),
            ("CLAUDE_CODE_OAUTH_TOKEN", "made-up-token".to_owned()),
            (
                "NODE_OPTIONS",
                "--preserve-symlinks --preserve-symlinks-main".to_owned(),
            ),
            ("EAWF_RUN", "RUN-00000007".to_owned()),
        ];
        for (name, value) in expected {
            assert_eq!(env(&request, name), Some(value), "{name}");
        }
        Ok(())
    }

    #[test]
    fn windows_request_render_routes_claude_through_powershell_without_git_bash() -> TestResult {
        let claude = render(claude_plan())?;
        let codex = render(Credential::ApiKey(Provider::Codex))?;
        for name in [
            "CLAUDE_CODE_USE_POWERSHELL_TOOL",
            "CLAUDE_CODE_DISABLE_WINDOWS_SHELL_LAUNCHER",
        ] {
            assert_eq!(env(&claude, name).as_deref(), Some("1"), "{name}");
            assert_eq!(env(&codex, name), None, "{name}");
        }
        for request in [&claude, &codex] {
            assert_eq!(env(request, "CLAUDE_CODE_GIT_BASH_PATH"), None);
            assert_eq!(env(request, "GH_TOKEN"), None);
            assert_eq!(env(request, "Path"), None);
        }
        assert_eq!(env(&claude, "ANTHROPIC_API_KEY").as_deref(), Some("parent"));
        assert_eq!(env(&codex, "ANTHROPIC_API_KEY"), None);
        Ok(())
    }

    #[test]
    fn windows_request_render_sends_egress_only_to_the_run_proxy() -> TestResult {
        let request = render(claude_plan())?;
        assert_eq!(
            serde_json::to_value(&request.network)?,
            json!({
                "egress": {"default": "deny"},
                "ingress": {"default": "allow", "hostLoopback": "allow"},
                "runtimeConfig": {"networkProxy": "http://127.0.0.1:49731"},
            })
        );
        for name in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
            assert_eq!(
                env(&request, name).as_deref(),
                Some("http://127.0.0.1:49731"),
                "{name}"
            );
        }
        assert_eq!(env(&request, "NO_PROXY").as_deref(), Some(""));
        Ok(())
    }

    #[test]
    fn windows_request_render_writes_only_the_workspace_and_run_folders() -> TestResult {
        let request = render(claude_plan())?;
        assert_eq!(request.process.cwd, WORKTREE);
        assert_eq!(
            request.filesystem.readwrite_paths,
            [
                WORKTREE.to_owned(),
                r"C:\Profiles\ABC\src\demo\.git\worktrees\demo-0001".to_owned(),
                format!(r"{RUN_DIR}\home"),
                format!(r"{RUN_DIR}\tmp"),
                r"C:\Profiles\ABC\AppData\Local\eawf\default\cache\toolchains\r1".to_owned(),
            ]
        );
        let mut job = container(Credential::ApiKey(Provider::Claude))?;
        let out = path(&format!(r"{RUN_DIR}\out"))?;
        job.workspace = Workspace::Output(out.clone());
        let request = job.request(&HubEnv::new(), listed)?;
        assert_eq!(request.process.cwd, out.as_str());
        assert_eq!(request.filesystem.readwrite_paths.first(), Some(&out.0));
        assert_eq!(request.filesystem.readwrite_paths.len(), 4);
        Ok(())
    }

    #[test]
    fn review_workspace_is_read_only_in_every_render() -> TestResult {
        let mut review = container(claude_plan())?;
        review.workspace = Workspace::ReadOnlyWorktree {
            path: path(WORKTREE)?,
            git_admin: path(ADMIN)?,
        };
        let review = review.request(&HubEnv::new(), listed)?;
        assert_eq!(review.process.cwd, WORKTREE);
        let writable = render(claude_plan())?.filesystem;
        for folder in [WORKTREE, ADMIN].map(str::to_owned) {
            assert!(review.filesystem.readonly_paths.contains(&folder));
            assert!(!review.filesystem.readwrite_paths.contains(&folder));
            assert!(writable.readwrite_paths.contains(&folder));
            assert!(!writable.readonly_paths.contains(&folder));
        }
        Ok(())
    }

    #[test]
    fn windows_request_lists_the_worktree_pointer_files_read_only() -> TestResult {
        let pointers = [
            format!(r"{WORKTREE}\.git"),
            format!(r"{ADMIN}\commondir"),
            format!(r"{ADMIN}\gitdir"),
            format!(r"{ADMIN}\config.worktree"),
        ];
        let filesystem = render(claude_plan())?.filesystem;
        for file in &pointers {
            assert!(filesystem.readonly_paths.contains(file), "{file}");
            assert!(!filesystem.readwrite_paths.contains(file), "{file}");
        }

        let mut job = container(Credential::ApiKey(Provider::Claude))?;
        job.workspace = Workspace::Output(path(&format!(r"{RUN_DIR}\out"))?);
        let readonly = job
            .request(&HubEnv::new(), listed)?
            .filesystem
            .readonly_paths;
        assert!(
            !readonly.iter().any(|path| pointers.contains(path)),
            "{readonly:?}"
        );
        Ok(())
    }

    #[test]
    fn windows_request_render_denies_credentials_configuration_and_hub_storage() -> TestResult {
        let request = render(claude_plan())?;
        let ea = format!(r"{MAIN}\.ea");
        assert_eq!(
            request.filesystem.denied_paths,
            [
                r"C:\Profiles\ABC\.aws",
                r"C:\Profiles\ABC\.ssh",
                r"C:\Profiles\ABC\.config\gh",
                r"C:\Profiles\ABC\.kube",
                r"C:\Profiles\ABC\.npmrc",
                r"C:\Profiles\ABC\.pypirc",
                r"C:\Profiles\ABC\.docker",
                r"C:\Profiles\ABC\.gnupg",
                r"C:\Profiles\ABC\AppData\Roaming\eawf",
                &format!(r"{ea}\state"),
                &format!(r"{ea}\worktrees"),
                &format!(r"{ea}\local"),
            ]
        );
        Ok(())
    }

    #[test]
    fn windows_request_render_names_no_folder_above_the_runs_own() -> TestResult {
        let mut container = container(claude_plan())?;
        let ea = format!(r"{MAIN}\.ea");
        let worktree = path(&format!(r"{ea}\worktrees\demo-0001"))?;
        container.workspace = Workspace::Worktree {
            path: worktree,
            git_admin: path(ADMIN)?,
        };
        let filesystem = container.request(&hub(), listed)?.filesystem;
        for own in &filesystem.readwrite_paths {
            for denied in &filesystem.denied_paths {
                assert!(
                    !holds(Path::new(denied), Path::new(own)),
                    "{denied} is above {own}"
                );
            }
        }
        for closed in ["state", "local"] {
            let closed = format!(r"{ea}\{closed}");
            assert!(filesystem.denied_paths.contains(&closed), "{closed}");
        }
        // Nothing granted lies above `.ea` or the hub home, so the
        // container opens neither.
        for closed in [ea.as_str(), HUB] {
            for folder in filesystem
                .readwrite_paths
                .iter()
                .chain(&filesystem.readonly_paths)
            {
                assert!(
                    !holds(Path::new(folder), Path::new(closed)),
                    "{folder} opens {closed}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn windows_request_render_denies_by_name_what_a_tool_folder_would_open() -> TestResult {
        let ea = format!(r"{MAIN}\.ea");
        for (tool, closed) in [
            (r"C:\Profiles\ABC\SRC", ea.as_str()),
            (r"C:\Profiles\ABC\AppData\Local\eawf", HUB),
        ] {
            let mut container = container(claude_plan())?;
            container.tools.codex = Some(path(tool)?);
            let denied = container.request(&hub(), listed)?.filesystem.denied_paths;
            assert!(denied.iter().any(|path| path == closed), "{denied:?}");
        }
        Ok(())
    }

    #[test]
    fn windows_request_names_the_main_checkout_folder_it_cannot_list() -> TestResult {
        for unlisted in [MAIN.to_owned(), format!(r"{MAIN}\.ea")] {
            let refused = container(claude_plan())?.request(&hub(), |folder| {
                if folder.as_str() == unlisted {
                    Err(io::Error::other("no"))
                } else {
                    listed(folder)
                }
            });
            assert_eq!(
                refused,
                Err(RequestError::Unlisted {
                    path: unlisted,
                    reason: "no".to_owned(),
                })
            );
        }
        Ok(())
    }

    #[test]
    fn windows_request_on_host_leaves_out_only_the_denied_paths_the_host_lacks() -> TestResult {
        let request = render(claude_plan())?;
        let unchanged = request.clone().on_host(|_| true)?;
        assert_eq!(unchanged, request);

        let lacking = [r"C:\Profiles\ABC\.config\gh", r"C:\Profiles\ABC\.kube"];
        let started = request.clone().on_host(|path| !lacking.contains(&path))?;
        let mut expected = request.filesystem.denied_paths.clone();
        expected.retain(|path| !lacking.contains(&path.as_str()));
        assert_eq!(started.filesystem.denied_paths, expected);
        assert_eq!(
            started.filesystem.denied_paths.len(),
            request.filesystem.denied_paths.len() - 2
        );
        assert_eq!(
            started.filesystem.readwrite_paths,
            request.filesystem.readwrite_paths
        );
        assert_eq!(
            started.filesystem.readonly_paths,
            request.filesystem.readonly_paths
        );
        assert_eq!(started.process, request.process);

        let denied = request.filesystem.denied_paths.clone();
        let none = request.on_host(|path| !denied.iter().any(|entry| entry == path))?;
        assert_eq!(none.filesystem.denied_paths, Vec::<String>::new());
        Ok(())
    }

    #[test]
    fn windows_request_on_host_refuses_a_granted_path_the_host_lacks() -> TestResult {
        let config = format!(r"{ADMIN}\config.worktree");
        let cache = r"C:\Profiles\ABC\AppData\Local\eawf\default\cache\toolchains\r1";
        for lacking in [config.as_str(), cache, WORKTREE] {
            let refused = render(claude_plan())?.on_host(|path| path != lacking);
            assert_eq!(
                refused,
                Err(RequestError::Missing {
                    path: lacking.to_owned()
                }),
                "{lacking}"
            );
        }
        Ok(())
    }

    #[test]
    fn windows_request_on_host_leaves_out_the_checkout_entries_that_are_gone() -> TestResult {
        let request = render(claude_plan())?;
        let gone = format!(r"{MAIN}\README.md");
        assert!(request.filesystem.readonly_paths.contains(&gone));

        let started = request.clone().on_host(|path| path != gone)?;

        let mut expected = request.filesystem.readonly_paths.clone();
        expected.retain(|path| *path != gone);
        assert_eq!(started.filesystem.readonly_paths, expected);
        assert_eq!(
            started.filesystem.denied_paths,
            request.filesystem.denied_paths
        );
        Ok(())
    }

    #[test]
    fn windows_request_on_host_refuses_a_gone_entry_the_run_needs_for_another_reason() -> TestResult
    {
        let mut container = container(claude_plan())?;
        let worker = format!(r"{MAIN}\SRC");
        container.tools.worker = vec![path(&worker)?];
        let request = container.request(&hub(), listed)?;
        assert_eq!(
            request.on_host(|path| path != worker),
            Err(RequestError::Missing { path: worker })
        );
        Ok(())
    }

    #[test]
    fn windows_request_on_host_grants_no_entry_that_holds_an_absent_denied_path() -> TestResult {
        // A repository in a folder of the profile that holds a store.
        for (main, entry, store) in [
            (
                r"C:\Profiles\ABC\.config",
                r"C:\Profiles\ABC\.config\GH",
                r"C:\Profiles\ABC\.config\gh",
            ),
            (
                r"C:\Profiles\ABC\AppData",
                r"C:\Profiles\ABC\AppData\Roaming",
                r"C:\Profiles\ABC\AppData\Roaming\eawf",
            ),
        ] {
            let mut container = container(claude_plan())?;
            container.main_checkout = path(main)?;
            let request = container.request(&hub(), |folder| {
                if folder.as_str() == main {
                    Ok(vec![HostEntry {
                        path: PolicyPath(entry.to_owned()),
                        folder: true,
                    }])
                } else {
                    Ok(Vec::new())
                }
            })?;
            let kept = request.clone().on_host(|_| true)?.filesystem;
            assert!(kept.readonly_paths.iter().any(|path| path == entry));
            assert!(kept.denied_paths.iter().any(|path| path == store));

            let without = request.on_host(|path| path != store)?.filesystem;
            assert!(!without.readonly_paths.iter().any(|path| path == entry));
            assert!(!without.denied_paths.iter().any(|path| path == store));
        }
        Ok(())
    }

    #[test]
    fn windows_request_on_host_refuses_a_tool_folder_that_holds_an_absent_denied_path() -> TestResult
    {
        let mut container = container(claude_plan())?;
        let readable = r"C:\Profiles\ABC\AppData\Roaming";
        let denied = r"C:\Profiles\ABC\AppData\Roaming\eawf";
        container.tools.codex = Some(path(readable)?);
        let request = container.request(&hub(), listed)?;
        assert_eq!(request.clone().on_host(|_| true)?, request);
        assert_eq!(
            request.on_host(|path| path != denied),
            Err(RequestError::DeniedInsideReadable {
                denied: denied.to_owned(),
                readable: readable.to_owned(),
            })
        );
        Ok(())
    }

    #[test]
    fn windows_request_names_no_folder_of_ea_that_ends_in_a_dot_or_a_space() -> TestResult {
        let denied = render(claude_plan())?.filesystem.denied_paths;
        let ending = |end: &str| denied.iter().find(|path| path.ends_with(end));
        assert_eq!((ending("."), ending(" ")), (None, None));
        let ea = format!(r"{MAIN}\.ea");
        assert!(denied.contains(&format!(r"{ea}\worktrees")));
        Ok(())
    }

    #[test]
    fn windows_request_render_grants_only_the_run_providers_store() -> TestResult {
        let codex = Credential::Codex {
            file: PathBuf::from(r"C:\Profiles\ABC\.codex\auth.json"),
        };
        let readonly = render(codex)?.filesystem.readonly_paths;
        assert_eq!(
            readonly.last().map(String::as_str),
            Some(r"C:\Profiles\ABC\.codex\auth.json")
        );
        assert!(!readonly.iter().any(|path| path.contains(r"ABC\.claude")));
        for claude in [claude_plan(), Credential::ApiKey(Provider::Claude)] {
            let readonly = render(claude)?.filesystem.readonly_paths;
            assert_eq!(
                readonly.last(),
                Some(&format!(r"{ADMIN}\config.worktree")),
                "no store follows the worktree pointer files"
            );
        }
        Ok(())
    }

    #[test]
    fn windows_request_holds_the_claude_token_in_its_environment_only() -> TestResult {
        let mut hub = hub();
        hub.insert("CLAUDE_CODE_OAUTH_TOKEN".into(), "parent".into());
        let mut request = container(claude_plan())?.request(&hub, listed)?;
        let shown = format!("{request:?}");
        assert!(shown.contains("CLAUDE_CODE_OAUTH_TOKEN"), "{shown}");
        assert!(!shown.contains("made-up-token"), "{shown}");
        let token_file = Path::new(HUB).join("claude-token");
        let filesystem = &request.filesystem;
        for granted in filesystem
            .readonly_paths
            .iter()
            .chain(&filesystem.readwrite_paths)
        {
            for closed in [token_file.as_path(), Path::new(r"C:\Profiles\ABC\.claude")] {
                assert!(!super::holds(Path::new(granted), closed), "{granted}");
            }
        }
        assert_eq!(
            request
                .process
                .env
                .remove("CLAUDE_CODE_OAUTH_TOKEN")
                .as_deref(),
            Some("made-up-token")
        );
        let rest = serde_json::to_string(&request)?;
        assert!(!rest.contains("made-up-token"), "{rest}");

        for other in [
            Credential::ApiKey(Provider::Claude),
            Credential::ApiKey(Provider::Codex),
        ] {
            let request = container(other)?.request(&hub, listed)?;
            assert_eq!(env(&request, "CLAUDE_CODE_OAUTH_TOKEN"), None);
        }
        Ok(())
    }

    #[test]
    fn windows_request_render_refuses_a_store_path_not_fully_qualified() -> TestResult {
        let relative = Credential::Codex {
            file: PathBuf::from(r"codex\auth.json"),
        };
        assert_eq!(
            container(relative)?.request(&HubEnv::new(), listed),
            Err(RequestError::NotFullyQualified {
                path: r"codex\auth.json".to_owned()
            })
        );
        Ok(())
    }

    #[test]
    fn windows_request_render_refuses_a_tool_folder_holding_the_path_separator() -> TestResult {
        let mut container = container(claude_plan())?;
        container.tools.node = path(r"C:\odd;dir")?;
        assert_eq!(
            container.request(&HubEnv::new(), listed),
            Err(RequestError::PathSeparator {
                path: r"C:\odd;dir".to_owned()
            })
        );
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn windows_request_render_refuses_a_passed_value_not_unicode() -> TestResult {
        use std::os::unix::ffi::OsStringExt;

        let mut hub = HubEnv::new();
        hub.insert(OsString::from("TERM"), OsString::from_vec(vec![0x66, 0xff]));
        let refused = container(claude_plan())?.request(&hub, listed);
        assert!(
            matches!(refused, Err(RequestError::NotUnicode { .. })),
            "{refused:?}"
        );
        Ok(())
    }

    #[test]
    fn windows_request_render_quotes_the_command_line_for_command_line_to_argv() -> TestResult {
        let program = path(r"C:\Program Files\nodejs\node.exe")?;
        let cases: [(&[&str], &str); 5] = [
            (&[], r#""C:\Program Files\nodejs\node.exe""#),
            (&["plain"], r#""C:\Program Files\nodejs\node.exe" plain"#),
            (&[""], r#""C:\Program Files\nodejs\node.exe" """#),
            (
                &[r"C:\a b\", r#"say "hi""#],
                r#""C:\Program Files\nodejs\node.exe" "C:\a b\\" "say \"hi\"""#,
            ),
            (
                &[r"a\\b", r#"x\"y"#],
                r#""C:\Program Files\nodejs\node.exe" a\\b "x\\\"y""#,
            ),
        ];
        for (args, line) in cases {
            let args: Vec<String> = args.iter().map(|&arg| arg.to_owned()).collect();
            assert_eq!(command_line(&program, &args), line, "{args:?}");
        }
        let bare = path(r"C:\Windows\System32\cmd.exe")?;
        assert_eq!(command_line(&bare, &[]), r"C:\Windows\System32\cmd.exe");
        Ok(())
    }

    #[test]
    fn windows_request_render_serialises_the_sdk_field_names() -> TestResult {
        let request = serde_json::to_value(render(Credential::ApiKey(Provider::Codex))?)?;
        let Value::Object(top) = &request else {
            return Err("request is not an object".into());
        };
        let keys: Vec<&str> = top.keys().map(String::as_str).collect();
        assert_eq!(keys, ["filesystem", "network", "process", "ui"]);
        let Value::Object(process) = &request["process"] else {
            return Err("process is not an object".into());
        };
        let keys: Vec<&str> = process.keys().map(String::as_str).collect();
        assert_eq!(keys, ["commandLine", "cwd", "env"]);
        let env: BTreeMap<String, String> =
            serde_json::from_value(request["process"]["env"].clone())?;
        assert!(env.contains_key("SYSTEMROOT"));
        Ok(())
    }
}
