//! The seatbelt back end on macOS: the Run's `(deny default)` profile, its
//! launcher command line with the `setrlimit` limits, and its environment.
//! Rendering them is plain code that builds and is tested on every
//! platform; only building the `sandbox-exec` command is macOS code.

use std::collections::{BTreeMap, BTreeSet};
use std::env::JoinPathsError;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::process::{Child, Command, Stdio};

use eawf_layout::Repo;
use eawf_model::keys::RunKey;

#[cfg(target_os = "macos")]
use crate::Confinement;
use crate::credential::{Credential, Provider};
use crate::env::{HubEnv, RunEnv, jail_env};
use crate::{Backend, LaunchError, hub_home};

/// The system's `sandbox-exec`, which applies the profile and starts the
/// Run's program under it.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// The shell that sets the process limit by `ulimit` and then replaces
/// itself with `sandbox-exec`, so the limit holds for the whole tree.
/// bash, not `/bin/sh`, because `/bin/sh` may be dash, whose `ulimit` has
/// no `-u`.
pub const LIMIT_SHELL: &str = "/bin/bash";

/// The Command Line Tools' programs. Their `git` comes before
/// `/usr/bin/git`, Apple's `xcrun` shim, which resolves the developer
/// folder through `/var` and asks the install service for the tools, both
/// closed to a Run.
const COMMAND_LINE_TOOLS_BIN: &str = "/Library/Developer/CommandLineTools/usr/bin";

/// The system floor of a Run's `PATH`, after its toolchain folders.
const PATH_FLOOR: [&str; 4] = ["/usr/local/bin", COMMAND_LINE_TOOLS_BIN, "/usr/bin", "/bin"];

/// The system links a Run passes through: `/etc` to reach its system
/// root, and `/var`, which a TLS client looks up while it evaluates
/// trust. Seatbelt checks the link itself as well as the path it resolves
/// to, so each link's own metadata is opened and nothing below it.
const SYSTEM_LINKS: [&str; 2] = ["/etc", "/var"];

/// The system roots every Run reads: programs, libraries, the command
/// line tools and certificates. `/etc` is a link to `/private/etc`;
/// seatbelt checks the link itself, so [`SYSTEM_LINKS`] opens its
/// metadata, and matches the files below it at the resolved path. The
/// rest of `/Library` stays closed, its system keychains included.
const SYSTEM_ROOTS: [&str; 8] = [
    "/usr",
    "/bin",
    "/sbin",
    "/System",
    "/Library/Developer",
    "/Library/Frameworks",
    "/private/etc",
    "/opt",
];

/// Where macOS mounts the volume that holds the operator's files, a second
/// path to every one of them below the `/System` a Run reads.
const DATA_VOLUME: &str = "/System/Volumes/Data";

/// The devices a Run reads only.
const DEVICES_READ: [&str; 2] = ["/dev/random", "/dev/urandom"];

/// The devices a Run reads and writes.
const DEVICES_WRITE: [&str; 6] = [
    "/dev/null",
    "/dev/zero",
    "/dev/tty",
    "/dev/dtracehelper",
    "/dev/stdout",
    "/dev/stderr",
];

/// The services certificate checks go through; a TLS client such as curl
/// asks the trust evaluation agent to verify the server's certificate. The
/// keychain is served by two of them as well, and stays closed: no rule
/// opens a keychain file.
const TRUST_SERVICES: [&str; 5] = [
    "com.apple.SecurityServer",
    "com.apple.securityd",
    "com.apple.trustd",
    "com.apple.trustd.agent",
    "com.apple.TrustEvaluationAgent",
];

/// The preference services Codex needs to load its configuration; under
/// `(deny default)` without them it refuses to start.
const PREFERENCE_SERVICES: [&str; 2] = ["com.apple.cfprefsd.daemon", "com.apple.cfprefsd.agent"];

/// The process envelope of a Run, set by `setrlimit` on the launcher
/// shell and inherited by every process of the tree. It holds no memory
/// limit: macOS refuses to set `RLIMIT_DATA`, and it accepts `RLIMIT_AS`
/// and `RLIMIT_RSS` (one limit there) without enforcing them, so no
/// `setrlimit` bounds the tree's memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// `RLIMIT_NPROC`: the most processes the operator's user may hold
    /// while the Run lives.
    pub tasks_max: u32,
}

/// The folder a Run works in, which is also its working directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Workspace {
    /// A Task or scratch worktree under the main checkout's worktrees
    /// folder, with the worktree's own git admin entry, the one writable
    /// part of the shared git directory.
    Worktree {
        /// The worktree's folder.
        path: PathBuf,
        /// `<main checkout>/.git/worktrees/<name>`.
        git_admin: PathBuf,
    },
    /// A Task worktree with its git admin entry that the Run reads and never
    /// writes: a reviewer Run works beside the Run whose worktree it is.
    ReadOnlyWorktree {
        /// The worktree's folder.
        path: PathBuf,
        /// `<main checkout>/.git/worktrees/<name>`.
        git_admin: PathBuf,
    },
    /// The output folder of a skill-job Run with no worktree.
    Output(PathBuf),
}

impl Workspace {
    /// Returns the folder the Run works and starts in.
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Worktree { path, .. }
            | Self::ReadOnlyWorktree { path, .. }
            | Self::Output(path) => path,
        }
    }
}

/// Everything one Run's seatbelt jail is rendered from. Every path is
/// absolute with its links resolved, because seatbelt matches the
/// resolved path, and names a folder or file that exists when the jail
/// starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunSandbox {
    /// The Run, named by `EAWF_RUN`.
    pub run: RunKey,
    /// The Run's private home folder `<hub home>/runs/<Run>/<home>`, the
    /// Run's `HOME`, which also tells where the hub home is.
    pub run_home: PathBuf,
    /// The Run's private temporary folder, the Run's `TMPDIR`.
    pub run_tmp: PathBuf,
    /// The loopback port of the Run's egress proxy endpoint, the one
    /// route out of the jail.
    pub proxy_port: u16,
    /// The main checkout, readable with its `.ea` folder hidden, and the
    /// hub home when it lies inside.
    pub main_checkout: PathBuf,
    /// The folder the Run works and starts in.
    pub workspace: Workspace,
    /// The toolchain folders found from the pinned `PATH`, readable and
    /// put on the Run's `PATH` ahead of the system floor.
    pub toolchain_dirs: Vec<PathBuf>,
    /// The per-repository toolchain cache, writable.
    pub toolchain_cache: PathBuf,
    /// The provider credential: the Codex login file is readable, the
    /// Claude token is in the environment alone.
    pub credential: Credential,
    /// The Run's limits.
    pub limits: Limits,
}

impl RunSandbox {
    /// Returns the Run's seatbelt profile: `(deny default)`, then allow
    /// rules for the same path classes as the Linux jail, a Codex Run's
    /// login file and loopback to the proxy port only. Seatbelt
    /// applies the last rule that matches, so the hidden `.ea` folder is
    /// denied after the main checkout is opened and before the workspace
    /// inside it is opened again. So is the hub home where an opened folder
    /// shows it.
    #[must_use]
    pub fn profile(&self) -> String {
        let mut profile = String::from("(version 1)\n(deny default)\n");
        let mut granted: Vec<&Path> = Vec::new();
        section(
            &mut profile,
            "processes of the Run, no setuid or setgid gain",
        );
        // Seatbelt applies the last matching rule, so the two denies
        // refuse what the allow before them opens: macOS has no
        // no-new-privileges flag, and a privileged program started here,
        // `sudo` among them, would run with its owner's rights.
        for rule in [
            "(allow process-exec)",
            "(deny process-exec (file-mode #o4000))",
            "(deny process-exec (file-mode #o2000))",
            "(allow process-fork)",
            "(allow signal (target same-sandbox))",
            "(allow sysctl-read)",
        ] {
            profile.push_str(rule);
            profile.push('\n');
        }
        section(&mut profile, "certificate trust and the keychain service");
        for service in TRUST_SERVICES {
            lookup(&mut profile, service);
        }
        if self.credential.provider() == Some(Provider::Codex) {
            section(
                &mut profile,
                "preferences Codex loads its configuration from",
            );
            for service in PREFERENCE_SERVICES {
                lookup(&mut profile, service);
            }
            profile.push_str(
                "(allow ipc-posix-shm-read-data (ipc-posix-name-prefix \"apple.cfprefs.\"))\n",
            );
        }
        // dyld reads the root folder's entries as every program starts
        // and aborts it with SIGABRT when the read is refused; the entry
        // names are all it opens, not one folder below them.
        section(&mut profile, "the root folder's entries, which dyld reads");
        profile.push_str("(allow file-read-data (literal \"/\"))\n");
        section(&mut profile, "system links, metadata only");
        for link in SYSTEM_LINKS.map(Path::new) {
            rule(&mut profile, "allow file-read-metadata", "literal", link);
        }
        section(&mut profile, "system roots, read-only");
        for root in SYSTEM_ROOTS.map(Path::new) {
            rule(&mut profile, READ, "subpath", root);
            granted.push(root);
        }
        // Closed in case seatbelt matches a file by the path the Run named
        // and not by the one it lies at.
        section(&mut profile, "the data volume mounted below a system root");
        rule(
            &mut profile,
            "deny file-read*",
            "subpath",
            Path::new(DATA_VOLUME),
        );
        section(&mut profile, "standard devices");
        for device in DEVICES_READ.map(Path::new) {
            rule(&mut profile, READ, "literal", device);
        }
        for device in DEVICES_WRITE.map(Path::new) {
            rule(&mut profile, READ_WRITE, "literal", device);
        }
        rule(&mut profile, READ_WRITE, "subpath", Path::new("/dev/fd"));
        granted.push(Path::new("/dev/fd"));
        section(&mut profile, "toolchain folders, read-only");
        for dir in &self.toolchain_dirs {
            rule(&mut profile, READ, "subpath", dir);
            granted.push(dir);
        }
        section(
            &mut profile,
            "main checkout, read-only, its hub storage hidden",
        );
        rule(&mut profile, READ, "subpath", &self.main_checkout);
        // `command` refuses the jail whose hub home cannot be hidden.
        let hidden = self.hidden_hub_home().unwrap_or_default();
        if !hidden.is_empty() {
            section(&mut profile, "the hub home inside a folder opened above");
            for hub_home in &hidden {
                rule(&mut profile, HIDE, "subpath", hub_home);
            }
            let read_only = self.toolchain_dirs.iter().map(PathBuf::as_path);
            for dir in hub_home::inside(&hidden, read_only.chain([self.main_checkout.as_path()])) {
                rule(&mut profile, READ, "subpath", dir);
            }
        }
        let ea = ea_dir(&self.main_checkout);
        rule(&mut profile, HIDE, "subpath", &ea);
        if let Workspace::ReadOnlyWorktree { path, git_admin } = &self.workspace {
            section(&mut profile, "worktree under review, read-only");
            for dir in [path, git_admin] {
                rule(&mut profile, READ, "subpath", dir);
                granted.push(dir);
            }
        }
        section(&mut profile, "Run folders and toolchain cache, read-write");
        let mut writable = match &self.workspace {
            Workspace::Worktree { path, git_admin } => vec![path.as_path(), git_admin],
            Workspace::Output(path) => vec![path.as_path()],
            Workspace::ReadOnlyWorktree { .. } => Vec::new(),
        };
        writable.extend([
            self.run_home.as_path(),
            &self.run_tmp,
            &self.toolchain_cache,
        ]);
        for dir in &writable {
            rule(&mut profile, READ_WRITE, "subpath", dir);
            granted.push(dir);
        }
        // A folder's own path is part of its subpath. A Run that moved one
        // of these folders into another could change its files where no
        // rule below names them and move it back, or leave a link in its
        // place for the hub to follow.
        section(
            &mut profile,
            "those folders themselves, never moved, removed or replaced",
        );
        for dir in &writable {
            rule(&mut profile, KEEP, "literal", dir);
        }
        if let Workspace::Worktree { path, git_admin } = &self.workspace {
            // Seatbelt applies the last matching rule, so these deny
            // writes inside the read-write workspace and admin entry: the
            // Run cannot steer the git the hub runs on the worktree.
            section(&mut profile, "worktree pointer files, read-only");
            let pointers = [
                path.join(".git"),
                git_admin.join("commondir"),
                git_admin.join("gitdir"),
                git_admin.join("config.worktree"),
            ];
            for file in &pointers {
                rule(&mut profile, "deny file-write*", "literal", file);
            }
            // A write through a second name of the file would pass the
            // path rules above, so no second name can be made.
            section(&mut profile, "worktree pointer files, no hard link");
            for file in &pointers {
                rule(&mut profile, "deny file-link", "literal", file);
            }
        }
        if let Credential::Codex { file } = &self.credential {
            section(
                &mut profile,
                "provider credential: the login file, read-only",
            );
            rule(&mut profile, READ, "literal", file);
            granted.push(file);
        }
        section(
            &mut profile,
            "folders above the granted paths, metadata only",
        );
        let above: BTreeSet<&Path> = granted
            .iter()
            .flat_map(|path| path.ancestors().skip(1))
            .collect();
        for dir in above {
            rule(&mut profile, "allow file-read-metadata", "literal", dir);
        }
        section(
            &mut profile,
            "network: loopback to the Run's egress proxy only",
        );
        // `localhost` is the one host name a seatbelt network filter takes
        // besides `*`; it matches the loopback addresses.
        let _ = writeln!(
            profile,
            "(allow network-outbound (remote ip \"localhost:{}\"))",
            self.proxy_port
        );
        profile
    }

    /// Returns every path at which the folders the profile opens show the
    /// hub home.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchError::JailUnavailable`] when the hub home cannot be
    /// hidden without hiding what the Run needs.
    fn hidden_hub_home(&self) -> Result<Vec<PathBuf>, LaunchError> {
        let read_only: Vec<&Path> = SYSTEM_ROOTS
            .iter()
            .map(Path::new)
            .chain(self.toolchain_dirs.iter().map(PathBuf::as_path))
            .chain([self.main_checkout.as_path()])
            .collect();
        hub_home::shown_at(
            &self.run_home,
            &read_only,
            &[self.workspace.path(), &self.toolchain_cache],
        )
        .map_err(|reason| LaunchError::JailUnavailable {
            backend: Backend::Seatbelt,
            reason,
        })
    }

    /// Returns the whole command line that starts `program` with `args`
    /// in the jail: `/bin/bash` sets the process limit by `ulimit`, which
    /// calls `setrlimit`, then replaces itself with `sandbox-exec`, which
    /// applies the profile and starts the program. The command line holds
    /// no variable value, so no secret shows in a process listing.
    #[must_use]
    pub fn argv(&self, program: &OsStr, args: &[OsString]) -> Vec<OsString> {
        let limits = format!("ulimit -u {} && exec \"$0\" \"$@\"", self.limits.tasks_max);
        let mut argv: Vec<OsString> = [LIMIT_SHELL, "-c", &limits, SANDBOX_EXEC, "-p"]
            .map(OsString::from)
            .into();
        argv.extend([self.profile().into(), program.to_owned()]);
        argv.extend(args.iter().cloned());
        argv
    }

    /// Returns the Run's environment: the jail allow-list with the private
    /// home and temporary folder at their own paths and the proxy
    /// variables naming the Run's proxy port.
    ///
    /// # Errors
    ///
    /// Returns a [`JoinPathsError`] when a toolchain folder holds the
    /// `PATH` separator and cannot be put on `PATH`.
    pub fn env(&self, hub: &HubEnv) -> Result<BTreeMap<OsString, OsString>, JoinPathsError> {
        let path = std::env::join_paths(
            self.toolchain_dirs
                .iter()
                .map(|dir| dir.as_os_str())
                .chain(PATH_FLOOR.map(OsStr::new)),
        )?;
        let mut env = jail_env(
            hub,
            &RunEnv {
                run: &self.run,
                credential: &self.credential,
                home: &self.run_home,
                tmp: &self.run_tmp,
                path: &path,
                toolchain_cache: &self.toolchain_cache,
            },
        );
        // The allow-list names the Linux relay's address; a seatbelt Run
        // reaches its proxy endpoint directly.
        let proxy = OsString::from(format!("http://127.0.0.1:{}", self.proxy_port));
        for name in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
            env.insert(name.into(), proxy.clone());
        }
        Ok(env)
    }

    /// Returns the command that starts `program` with `args` in the jail,
    /// in a process group of its own so the whole tree can be signalled,
    /// started in the workspace, its environment built from scratch so
    /// nothing of the hub's is inherited. The caller sets the standard
    /// streams and spawns it.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchError::JailUnavailable`] when the Command Line
    /// Tools are not installed, its reason naming `xcode-select --install`,
    /// when a toolchain folder cannot be put on `PATH`, or when a folder the
    /// profile opens shows the hub home and it cannot be hidden.
    #[cfg(target_os = "macos")]
    pub fn command(
        &self,
        hub: &HubEnv,
        program: &OsStr,
        args: &[OsString],
    ) -> Result<Command, LaunchError> {
        require_command_line_tools(Path::exists)?;
        self.hidden_hub_home()?;
        let mut command = self.in_run_folders(hub, LIMIT_SHELL.as_ref())?;
        command.args(self.argv(program, args).into_iter().skip(1));
        Ok(command)
    }

    /// Returns the command that starts `program` with `args` with no jail
    /// around it: the Run's folders, environment and process group, and the
    /// hub's `LLVM_PROFILE_FILE` when it has one, but no `sandbox-exec`.
    /// Only the hub's tests and the escape rows' red runs build it.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchError::JailUnavailable`] when a toolchain folder
    /// cannot be put on `PATH`.
    #[cfg(all(target_os = "macos", feature = "jail-off"))]
    pub fn unjailed_command(
        &self,
        hub: &HubEnv,
        program: &OsStr,
        args: &[OsString],
    ) -> Result<Command, LaunchError> {
        let mut command = self.in_run_folders(hub, program)?;
        command.args(args);
        // A coverage build's program started without its profile pattern
        // writes the profile into the workspace, which the tests read.
        if let Some(profile) = hub.get(OsStr::new("LLVM_PROFILE_FILE")) {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        Ok(command)
    }

    /// Returns the command that starts `program` in the workspace, in a
    /// process group of its own, with the Run's environment and nothing of
    /// the hub's.
    #[cfg(target_os = "macos")]
    fn in_run_folders(&self, hub: &HubEnv, program: &OsStr) -> Result<Command, LaunchError> {
        use std::os::unix::process::CommandExt as _;

        let env = self
            .env(hub)
            .map_err(|error| LaunchError::JailUnavailable {
                backend: Backend::Seatbelt,
                reason: format!("a toolchain folder cannot be put on PATH: {error}"),
            })?;
        let mut command = eawf_layout::process::command(program);
        command
            .current_dir(self.workspace.path())
            .env_clear()
            .envs(env)
            .process_group(0);
        Ok(command)
    }
}

/// Starts `program` with `args` as the Run `sandbox` describes: under
/// `sandbox-exec` with its seatbelt profile, or, with
/// [`Confinement::Off`], with the Run's folders and environment and no
/// jail. The process leads a process group of its own. Standard input and
/// output are piped, as the worker protocol runs over them, and so is standard
/// error, which the caller reads until it closes, as a worker that fills the
/// pipe stops. The program inherits no other open file: it would keep a
/// pipe the hub makes for another program at that moment open for as long as
/// the Run lasts. The hub's other children, as git, end soon and give back
/// what they inherit.
///
/// `hub` is the hub's own environment, read by name only.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`] when the Command Line Tools
/// are not installed, a toolchain folder cannot be put on `PATH` or the
/// launcher cannot be started; no process starts then.
#[cfg(target_os = "macos")]
pub fn launch_run(
    sandbox: &RunSandbox,
    hub: &HubEnv,
    program: &OsStr,
    args: &[OsString],
    confinement: Confinement,
) -> Result<Child, LaunchError> {
    let mut command = match confinement {
        Confinement::Jail => sandbox.command(hub, program, args)?,
        #[cfg(feature = "jail-off")]
        Confinement::Off => sandbox.unjailed_command(hub, program, args)?,
    };
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    eawf_platform::process::inherit_only_streams(&mut command)
        .and_then(|()| command.spawn())
        .map_err(|error| LaunchError::JailUnavailable {
            backend: Backend::Seatbelt,
            reason: format!(
                "cannot start {}: {error}",
                command.get_program().to_string_lossy()
            ),
        })
}

/// Checks that the Command Line Tools' `git` is installed, `exists`
/// telling whether a path exists. A Run's `git` is theirs: without them
/// only the system's shim is left, which cannot work in the jail.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`] naming `xcode-select --install`
/// when `exists` says the tools' `git` is missing.
// Built for the tests on every Unix, where the rendered paths match.
#[cfg(any(all(test, unix), target_os = "macos"))]
fn require_command_line_tools(exists: impl FnOnce(&Path) -> bool) -> Result<(), LaunchError> {
    let git = Path::new(COMMAND_LINE_TOOLS_BIN).join("git");
    if exists(&git) {
        return Ok(());
    }
    Err(LaunchError::JailUnavailable {
        backend: Backend::Seatbelt,
        reason: format!(
            "the Command Line Tools are not installed ({} is missing); run `xcode-select --install` and start the Run again",
            git.display()
        ),
    })
}

/// The operations of a read-only rule.
const READ: &str = "allow file-read*";

/// The operations of a read-write rule.
const READ_WRITE: &str = "allow file-read* file-write*";

/// The operations of a rule that keeps a folder at its path: moving or
/// removing it unlinks the path, and moving another file or folder there,
/// or exchanging the two, creates it.
const KEEP: &str = "deny file-write-unlink file-write-create";

/// The operations of a rule that hides a folder inside a visible one.
const HIDE: &str = "deny file-read* file-write*";

/// Returns `<main checkout>/.ea`, the hub storage the jail hides.
fn ea_dir(main_checkout: &Path) -> PathBuf {
    main_checkout.join(Repo::EA_DIR_REL.trim_end_matches('/'))
}

fn section(profile: &mut String, title: &str) {
    let _ = writeln!(profile, "; {title}");
}

fn lookup(profile: &mut String, service: &str) {
    let _ = writeln!(profile, "(allow mach-lookup (global-name \"{service}\"))");
}

fn rule(profile: &mut String, operations: &str, filter: &str, path: &Path) {
    let _ = writeln!(profile, "({operations} ({filter} {}))", quote(path));
}

/// Returns `path` as a seatbelt string literal, `\` and `"` escaped.
/// macOS file names are UTF-8, so the lossy conversion never replaces a
/// byte of a path the hub resolved there.
fn quote(path: &Path) -> String {
    let mut quoted = String::from("\"");
    for c in path.to_string_lossy().chars() {
        if matches!(c, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(c);
    }
    quoted.push('"');
    quoted
}

/// Refuses `command`: a bare command carries none of the Run folders the
/// seatbelt profile is rendered from; [`launch_run`] starts a Run.
///
/// # Errors
///
/// Always returns [`LaunchError::JailUnavailable`]; no process starts.
#[cfg(target_os = "macos")]
pub fn launch(_command: &Command) -> Result<Child, LaunchError> {
    Err(LaunchError::JailUnavailable {
        backend: Backend::Seatbelt,
        reason: "a command outside a worker Run has no seatbelt jail in this release".to_owned(),
    })
}

// The profile names Unix paths and `PATH` joins with `:`; a Windows build
// joins paths with `\` and `;`, so the rendered text differs there.
#[cfg(all(test, unix))]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::path::{Path, PathBuf};

    use eawf_layout::Repo;

    use super::{
        LIMIT_SHELL, Limits, RunSandbox, SANDBOX_EXEC, Workspace, require_command_line_tools,
    };
    use crate::credential::{Credential, Provider, claude_plan};
    use crate::env::HubEnv;
    use crate::{Backend, LaunchError};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// The rendered profile of [`sandbox`] with a Claude subscription
    /// login.
    const GOLDEN: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/seatbelt/profile.sb"
    ));

    /// A root that stands for the hub's machine; every rendered path is
    /// below it.
    fn root() -> PathBuf {
        Path::new("/").join("r")
    }

    fn sandbox(credential: Credential) -> Result<RunSandbox, Box<dyn std::error::Error>> {
        let root = root();
        let main = root.join("main");
        Ok(RunSandbox {
            run: "RUN-00000042".parse()?,
            run_home: root.join("hub home/runs/RUN-00000042/home"),
            run_tmp: root.join("hub home/runs/RUN-00000042/tmp"),
            proxy_port: 49_152,
            workspace: Workspace::Worktree {
                path: main.join(Repo::WORKTREES_DIR_REL).join("wt"),
                git_admin: main.join(".git/worktrees/wt"),
            },
            main_checkout: main,
            toolchain_dirs: vec![root.join("home/.cargo/bin"), root.join("home/.rustup")],
            toolchain_cache: root.join("cache/toolchains/repo"),
            credential,
            limits: Limits { tasks_max: 1024 },
        })
    }

    fn codex() -> Credential {
        Credential::Codex {
            file: root().join("home/.codex/auth.json"),
        }
    }

    fn api_key() -> Credential {
        Credential::ApiKey(Provider::Claude)
    }

    fn lines(profile: &str) -> Vec<&str> {
        profile
            .lines()
            .filter(|line| !line.starts_with(';'))
            .collect()
    }

    #[test]
    fn seatbelt_profile_golden_matches_the_fixture() -> TestResult {
        assert_eq!(sandbox(claude_plan())?.profile(), GOLDEN);
        Ok(())
    }

    /// Whether `profile` lets a Run read `path`: the last rule that matches
    /// it decides, as in seatbelt.
    fn reads(profile: &str, path: &Path) -> bool {
        lines(profile)
            .into_iter()
            .filter(|line| line.contains("file-read*"))
            .rfind(|line| {
                let named = line.split('"').nth(1).map(Path::new);
                if line.contains("(subpath ") {
                    named.is_some_and(|named| path.starts_with(named))
                } else {
                    named == Some(path)
                }
            })
            .is_some_and(|line| line.starts_with("(allow "))
    }

    #[test]
    fn seatbelt_profile_hides_a_hub_home_inside_a_folder_it_opens() -> TestResult {
        let hub = root().join("main/data/hub home");
        let run_dir = hub.join("runs/ABC-RUN-00000042");
        for credential in [claude_plan(), codex(), api_key(), Credential::None] {
            let mut run = sandbox(credential)?;
            run.run_home = run_dir.join("home");
            run.run_tmp = run_dir.join("tmp");
            run.toolchain_cache = run_dir.join("cache");
            run.toolchain_dirs.push(hub.join("tools"));
            let mut review = run.clone();
            review.workspace = Workspace::ReadOnlyWorktree {
                path: run.workspace.path().to_path_buf(),
                git_admin: run.main_checkout.join(".git/worktrees/wt"),
            };
            for sandbox in [run, review] {
                let profile = sandbox.profile();
                for closed in [
                    "claude-token",
                    "registry.json",
                    "runs/ABC-RUN-00000043/home/x",
                ] {
                    assert!(!reads(&profile, &hub.join(closed)), "{closed}: {profile}");
                }
                for open in [
                    sandbox.main_checkout.join("README"),
                    sandbox.workspace.path().join("src"),
                    sandbox.run_home.join("x"),
                    sandbox.run_tmp.join("x"),
                    sandbox.toolchain_cache.join("x"),
                    hub.join("tools/x"),
                ] {
                    assert!(reads(&profile, &open), "{}: {profile}", open.display());
                }
            }
        }
        Ok(())
    }

    #[test]
    fn seatbelt_jail_that_cannot_hide_the_hub_home_is_refused() -> TestResult {
        let mut whole = sandbox(claude_plan())?;
        assert!(whole.hidden_hub_home().is_ok());
        whole.main_checkout = root().join("hub home");
        assert!(matches!(
            whole.hidden_hub_home(),
            Err(LaunchError::JailUnavailable { reason, .. }) if reason.contains("hub home")
        ));
        Ok(())
    }

    #[test]
    fn no_credential_seatbelt_profile_grants_no_keychain_folder_or_login_file() -> TestResult {
        let jail = sandbox(Credential::None)?;
        let profile = jail.profile();
        for store in ["Keychains", ".credentials.json", "auth.json", "cfprefs"] {
            assert!(!profile.contains(store), "{store}: {profile}");
        }
        // A Codex login does open its own store, so the check above can fail.
        assert!(sandbox(codex())?.profile().contains("auth.json"));
        let hub: HubEnv = [
            "CLAUDE_CODE_OAUTH_TOKEN",
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
        ]
        .map(|name| (OsString::from(name), OsString::from("parent")))
        .into();
        let env = jail.env(&hub)?;
        for name in env.keys().filter_map(|name| name.to_str()) {
            for family in ["CLAUDE_", "ANTHROPIC_", "OPENAI_", "CODEX_"] {
                assert!(!name.starts_with(family), "{name}");
            }
        }
        Ok(())
    }

    #[test]
    fn seatbelt_profile_opens_neither_the_gate_home_nor_its_socket() -> TestResult {
        for credential in [claude_plan(), codex(), api_key()] {
            let sandbox = sandbox(credential)?;
            let run_dir = sandbox.run_home.parent().ok_or("no Run home")?;
            let profile = sandbox.profile();
            let opened: Vec<&str> = lines(&profile)
                .into_iter()
                .filter(|line| line.starts_with("(allow file-read* "))
                .filter_map(|line| line.split('"').nth(1))
                .collect();
            assert!(
                opened
                    .iter()
                    .any(|path| sandbox.run_home == Path::new(path))
            );
            for gate in ["gate-home", "gate-proxy.sock"] {
                let gate = run_dir.join(gate);
                assert!(
                    !opened.iter().any(|path| gate.starts_with(path)),
                    "{}: {profile}",
                    gate.display()
                );
            }
        }
        Ok(())
    }

    #[test]
    fn seatbelt_profile_golden_opens_with_deny_default_and_no_open_network() -> TestResult {
        for credential in [claude_plan(), codex(), api_key()] {
            let profile = sandbox(credential)?.profile();
            assert_eq!(lines(&profile)[..2], ["(version 1)", "(deny default)"]);
            assert!(!profile.contains("(allow network*"), "{profile}");
            assert!(!profile.contains("(allow default"), "{profile}");
            let network: Vec<_> = lines(&profile)
                .into_iter()
                .filter(|line| line.contains("network"))
                .collect();
            assert_eq!(
                network,
                ["(allow network-outbound (remote ip \"localhost:49152\"))"]
            );
        }
        Ok(())
    }

    #[test]
    fn seatbelt_profile_reads_the_root_folder_listing_and_nothing_below_it() -> TestResult {
        for credential in [claude_plan(), codex(), api_key()] {
            let profile = sandbox(credential)?.profile();
            let root: Vec<_> = lines(&profile)
                .into_iter()
                .filter(|line| line.ends_with(" \"/\"))"))
                .collect();
            assert_eq!(
                root,
                [
                    "(allow file-read-data (literal \"/\"))",
                    "(allow file-read-metadata (literal \"/\"))",
                ],
                "{profile}"
            );
        }
        Ok(())
    }

    #[test]
    fn seatbelt_profile_reads_the_etc_link_metadata() -> TestResult {
        for credential in [claude_plan(), codex(), api_key()] {
            let profile = sandbox(credential)?.profile();
            let rules = lines(&profile);
            let etc: Vec<_> = rules
                .iter()
                .filter(|line| line.contains("\"/etc\""))
                .copied()
                .collect();
            assert_eq!(
                etc,
                ["(allow file-read-metadata (literal \"/etc\"))"],
                "{profile}"
            );
            let root = rules
                .iter()
                .position(|line| *line == "(allow file-read-data (literal \"/\"))")
                .ok_or("no root folder rule")?;
            assert_eq!(rules.get(root + 1), Some(&etc[0]), "{profile}");
        }
        Ok(())
    }

    #[test]
    fn seatbelt_profile_closes_the_data_volume_below_the_system_root() -> TestResult {
        for credential in [claude_plan(), codex(), api_key()] {
            let profile = sandbox(credential)?.profile();
            let rules = lines(&profile);
            let at = |wanted: &str| rules.iter().position(|line| *line == wanted);
            let system = at("(allow file-read* (subpath \"/System\"))");
            let data = at("(deny file-read* (subpath \"/System/Volumes/Data\"))");
            assert!(system.is_some() && data > system, "{profile}");
            assert_eq!(
                rules
                    .iter()
                    .filter(|line| line.contains("\"/System"))
                    .count(),
                2,
                "no later rule opens it again: {profile}"
            );
        }
        Ok(())
    }

    #[test]
    fn seatbelt_profile_lets_tls_clients_reach_the_trust_service() -> TestResult {
        for credential in [claude_plan(), codex(), api_key()] {
            let profile = sandbox(credential)?.profile();
            let rules = lines(&profile);
            for service in ["com.apple.TrustEvaluationAgent", "com.apple.trustd.agent"] {
                let lookup = format!("(allow mach-lookup (global-name \"{service}\"))");
                assert_eq!(
                    rules.iter().filter(|line| **line == lookup).count(),
                    1,
                    "{profile}"
                );
            }
            let var: Vec<_> = rules
                .iter()
                .filter(|line| line.contains("\"/var"))
                .copied()
                .collect();
            assert_eq!(
                var,
                ["(allow file-read-metadata (literal \"/var\"))"],
                "{profile}"
            );
            let root = rules
                .iter()
                .position(|line| *line == "(allow file-read-data (literal \"/\"))")
                .ok_or("no root folder rule")?;
            assert_eq!(
                rules.get(root + 1..root + 3),
                Some(
                    [
                        "(allow file-read-metadata (literal \"/etc\"))",
                        "(allow file-read-metadata (literal \"/var\"))",
                    ]
                    .as_slice()
                ),
                "{profile}"
            );
        }
        Ok(())
    }

    #[test]
    fn seatbelt_profile_refuses_exec_of_setuid_and_setgid_programs() -> TestResult {
        for credential in [claude_plan(), codex(), api_key()] {
            let profile = sandbox(credential)?.profile();
            let rules = lines(&profile);
            let exec: Vec<_> = rules
                .iter()
                .filter(|line| line.contains("process-exec"))
                .copied()
                .collect();
            assert_eq!(
                exec,
                [
                    "(allow process-exec)",
                    "(deny process-exec (file-mode #o4000))",
                    "(deny process-exec (file-mode #o2000))",
                ],
                "{profile}"
            );
        }
        Ok(())
    }

    #[test]
    fn seatbelt_profile_golden_follows_the_proxy_port() -> TestResult {
        for port in [1, 65_535] {
            let mut sandbox = sandbox(api_key())?;
            sandbox.proxy_port = port;
            let profile = sandbox.profile();
            let rule = format!("(allow network-outbound (remote ip \"localhost:{port}\"))");
            assert!(profile.ends_with(&format!("{rule}\n")), "{profile}");
        }
        Ok(())
    }

    #[test]
    fn seatbelt_plan_run_of_claude_opens_no_keychain_and_shows_its_token_in_no_argument()
    -> TestResult {
        let jail = sandbox(claude_plan())?;
        // An API key login opens nothing, so neither does the plan login.
        assert_eq!(jail.profile(), sandbox(api_key())?.profile());
        for credential in [claude_plan(), codex(), api_key()] {
            let profile = sandbox(credential)?.profile();
            for closed in ["Keychains", ".claude", "/r/home/Library", "made-up-token"] {
                assert!(!profile.contains(closed), "{closed}: {profile}");
            }
        }
        let hub: HubEnv = [("CLAUDE_CODE_OAUTH_TOKEN".into(), "parent".into())].into();
        for arg in jail.argv(OsStr::new("worker"), &[]) {
            assert!(!arg.to_string_lossy().contains("made-up-token"), "{arg:?}");
        }
        assert_eq!(
            jail.env(&hub)?.get(OsStr::new("CLAUDE_CODE_OAUTH_TOKEN")),
            Some(&OsString::from("made-up-token"))
        );
        Ok(())
    }

    #[test]
    fn seatbelt_profile_golden_reads_the_codex_file_and_nothing_beside_it() -> TestResult {
        let profile = sandbox(codex())?.profile();
        assert!(
            profile.contains("(allow file-read* (literal \"/r/home/.codex/auth.json\"))"),
            "{profile}"
        );
        assert!(
            profile.contains("(allow file-read-metadata (literal \"/r/home/.codex\"))"),
            "{profile}"
        );
        assert!(!profile.contains("(subpath \"/r/home/.codex"), "{profile}");
        assert!(profile.contains("com.apple.cfprefsd.agent"), "{profile}");
        assert!(!sandbox(claude_plan())?.profile().contains("cfprefsd"));
        Ok(())
    }

    #[test]
    fn seatbelt_profile_golden_hides_the_hub_storage_inside_the_checkout() -> TestResult {
        let profile = sandbox(api_key())?.profile();
        let at = |rule: &str| {
            profile
                .lines()
                .position(|line| line == rule)
                .ok_or_else(|| format!("{rule} missing from {profile}"))
        };
        let ea = format!("/r/main/{}", Repo::EA_DIR_REL.trim_end_matches('/'));
        let worktrees = format!("/r/main/{}", Repo::WORKTREES_DIR_REL.trim_end_matches('/'));
        let checkout = at("(allow file-read* (subpath \"/r/main\"))")?;
        let hidden = at(&format!("(deny file-read* file-write* (subpath \"{ea}\"))"))?;
        let workspace = at(&format!(
            "(allow file-read* file-write* (subpath \"{worktrees}/wt\"))"
        ))?;
        let above = at(&format!(
            "(allow file-read-metadata (literal \"{worktrees}\"))"
        ))?;
        assert!(checkout < hidden && hidden < workspace && hidden < above);
        Ok(())
    }

    #[test]
    fn seatbelt_profile_denies_writes_to_the_worktree_pointer_files() -> TestResult {
        let worktree = format!("/r/main/{}", Repo::WORKTREES_DIR_REL.trim_end_matches('/'));
        let denied = [
            format!("{worktree}/wt/.git"),
            "/r/main/.git/worktrees/wt/commondir".to_owned(),
            "/r/main/.git/worktrees/wt/gitdir".to_owned(),
            "/r/main/.git/worktrees/wt/config.worktree".to_owned(),
        ]
        .map(|file| format!("(deny file-write* (literal \"{file}\"))"));
        for credential in [claude_plan(), codex(), api_key()] {
            let profile = sandbox(credential)?.profile();
            let rules = lines(&profile);
            let last_read_write = rules
                .iter()
                .rposition(|line| line.starts_with("(allow file-read* file-write* (subpath "))
                .ok_or("no read-write subpath rule")?;
            let at = rules
                .iter()
                .position(|line| *line == denied[0])
                .ok_or_else(|| format!("{} missing from {profile}", denied[0]))?;
            assert!(last_read_write < at, "{profile}");
            let want: Vec<&str> = denied.iter().map(String::as_str).collect();
            assert_eq!(rules.get(at..at + want.len()), Some(want.as_slice()));
        }

        let mut output = sandbox(api_key())?;
        output.workspace = Workspace::Output(root().join("hub home/runs/RUN-00000042/out"));
        assert!(!output.profile().contains("(deny file-write*"));
        Ok(())
    }

    #[test]
    fn review_workspace_is_read_only_in_every_render() -> TestResult {
        let writable = sandbox(claude_plan())?;
        let Workspace::Worktree { path, git_admin } = writable.workspace.clone() else {
            return Err("the sandbox has no worktree".into());
        };
        let folders = [path.clone(), git_admin.clone()];
        let mut review = writable.clone();
        review.workspace = Workspace::ReadOnlyWorktree { path, git_admin };
        let hidden = format!(
            "(deny file-read* file-write* (subpath \"{}\"))",
            super::ea_dir(&review.main_checkout).display()
        );
        let (review, writable) = (review.profile(), writable.profile());
        for folder in folders.map(|folder| folder.display().to_string()) {
            let read = format!("(allow file-read* (subpath \"{folder}\"))");
            let write = format!("(allow file-read* file-write* (subpath \"{folder}\"))");
            assert!(
                review.find(&hidden) < review.find(&read),
                "opened after the hub storage is hidden: {review}"
            );
            let writes = |line: &&str| line.contains("file-write") && line.contains(&folder);
            assert_eq!(review.lines().find(writes), None, "{review}");
            assert!(writable.contains(&write), "{writable}");
        }
        Ok(())
    }

    #[test]
    fn seatbelt_profile_denies_hard_links_to_the_pointer_files() -> TestResult {
        let worktree = format!("/r/main/{}", Repo::WORKTREES_DIR_REL.trim_end_matches('/'));
        let denied = [
            format!("{worktree}/wt/.git"),
            "/r/main/.git/worktrees/wt/commondir".to_owned(),
            "/r/main/.git/worktrees/wt/gitdir".to_owned(),
            "/r/main/.git/worktrees/wt/config.worktree".to_owned(),
        ]
        .map(|file| format!("(deny file-link (literal \"{file}\"))"));
        for credential in [claude_plan(), codex(), api_key()] {
            let profile = sandbox(credential)?.profile();
            let rules = lines(&profile);
            let links: Vec<_> = rules
                .iter()
                .filter(|line| line.contains("file-link"))
                .copied()
                .collect();
            assert_eq!(links, denied, "{profile}");
            let last_read_write = rules
                .iter()
                .rposition(|line| line.starts_with("(allow file-read* file-write* (subpath "))
                .ok_or("no read-write subpath rule")?;
            let first = rules.iter().position(|line| *line == denied[0]);
            assert!(first > Some(last_read_write), "{profile}");
        }

        let mut output = sandbox(api_key())?;
        output.workspace = Workspace::Output(root().join("hub home/runs/RUN-00000042/out"));
        assert!(!output.profile().contains("file-link"));
        Ok(())
    }

    #[test]
    fn seatbelt_profile_keeps_every_writable_folder_at_its_path() -> TestResult {
        let run = "/r/hub home/runs/RUN-00000042";
        let worktree = format!(
            "/r/main/{}/wt",
            Repo::WORKTREES_DIR_REL.trim_end_matches('/')
        );
        let output = format!("{run}/out");
        let own = [
            format!("{run}/home"),
            format!("{run}/tmp"),
            "/r/cache/toolchains/repo".to_owned(),
        ];
        let admin = "/r/main/.git/worktrees/wt".to_owned();
        for credential in [claude_plan(), codex(), api_key()] {
            let in_worktree = sandbox(credential)?;
            let mut in_output = in_worktree.clone();
            in_output.workspace = Workspace::Output(output.clone().into());
            for (sandbox, workspace) in [
                (in_worktree, vec![worktree.clone(), admin.clone()]),
                (in_output, vec![output.clone()]),
            ] {
                let folders = [workspace, own.to_vec()].concat();
                let profile = sandbox.profile();
                let rules = lines(&profile);
                let kept: Vec<_> = rules
                    .iter()
                    .filter(|line| line.contains("file-write-unlink"))
                    .copied()
                    .collect();
                let want: Vec<_> = folders
                    .iter()
                    .map(|dir| {
                        format!("(deny file-write-unlink file-write-create (literal \"{dir}\"))")
                    })
                    .collect();
                assert_eq!(kept, want, "{profile}");
                let last_write = rules
                    .iter()
                    .rposition(|line| line.starts_with("(allow") && line.contains("file-write"));
                let first = rules.iter().position(|line| *line == want[0]);
                assert!(first > last_write, "{profile}");
                // A protected file lies directly in a kept folder, so no
                // folder between the two can be moved.
                for line in rules
                    .iter()
                    .filter(|line| line.starts_with("(deny file-write* (literal "))
                {
                    let file = line.split('"').nth(1).ok_or("no path")?;
                    let parent = Path::new(file).parent().and_then(Path::to_str);
                    assert!(
                        folders.iter().any(|dir| parent == Some(dir.as_str())),
                        "{line}"
                    );
                }
            }
        }
        Ok(())
    }

    #[test]
    fn seatbelt_profile_golden_grants_an_output_folder_with_no_git_entry() -> TestResult {
        let mut sandbox = sandbox(api_key())?;
        sandbox.workspace = Workspace::Output(root().join("hub home/runs/RUN-00000042/out"));
        let profile = sandbox.profile();
        assert!(
            profile.contains(
                "(allow file-read* file-write* (subpath \"/r/hub home/runs/RUN-00000042/out\"))"
            ),
            "{profile}"
        );
        assert!(!profile.contains(".git/worktrees"), "{profile}");
        Ok(())
    }

    #[test]
    fn seatbelt_profile_golden_escapes_quotes_and_backslashes_in_paths() -> TestResult {
        let mut sandbox = sandbox(api_key())?;
        sandbox.toolchain_dirs = vec![root().join("a\"b\\c")];
        let profile = sandbox.profile();
        assert!(
            profile.contains(r#"(allow file-read* (subpath "/r/a\"b\\c"))"#),
            "{profile}"
        );
        Ok(())
    }

    #[test]
    fn seatbelt_argv_sets_the_limits_before_sandbox_exec() -> TestResult {
        let sandbox = sandbox(api_key())?;
        let argv = sandbox.argv(OsStr::new("worker"), &[OsString::from("--stdio")]);
        let script = "ulimit -u 1024 && exec \"$0\" \"$@\"";
        let profile = sandbox.profile();
        let expected: Vec<&OsStr> = [
            LIMIT_SHELL,
            "-c",
            script,
            SANDBOX_EXEC,
            "-p",
            &profile,
            "worker",
            "--stdio",
        ]
        .map(OsStr::new)
        .into();
        assert_eq!(
            argv.iter().map(OsString::as_os_str).collect::<Vec<_>>(),
            expected
        );
        Ok(())
    }

    fn hub() -> HubEnv {
        [("GH_TOKEN", "parent"), ("TERM", "parent")]
            .into_iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
    }

    #[test]
    fn seatbelt_env_names_the_proxy_port_and_the_run_folders() -> TestResult {
        let mut sandbox = sandbox(api_key())?;
        sandbox.toolchain_dirs.clear();
        let env = sandbox.env(&hub())?;
        let value = |name: &str| env.get(OsStr::new(name)).and_then(|value| value.to_str());
        for name in ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"] {
            assert_eq!(value(name), Some("http://127.0.0.1:49152"), "{name}");
        }
        assert_eq!(value("HOME"), Some("/r/hub home/runs/RUN-00000042/home"));
        assert_eq!(value("TMPDIR"), Some("/r/hub home/runs/RUN-00000042/tmp"));
        assert_eq!(
            value("PATH"),
            Some("/usr/local/bin:/Library/Developer/CommandLineTools/usr/bin:/usr/bin:/bin")
        );
        assert_eq!(value("TERM"), Some("parent"));
        assert_eq!(value("GH_TOKEN"), None);
        Ok(())
    }

    #[test]
    fn macos_command_line_tools_missing_refuses_the_run_with_xcode_select() {
        let mut asked = Vec::new();
        let result = require_command_line_tools(|path| {
            asked.push(path.to_path_buf());
            false
        });
        assert!(
            matches!(
                &result,
                Err(LaunchError::JailUnavailable {
                    backend: Backend::Seatbelt,
                    reason,
                }) if reason.contains("xcode-select --install")
            ),
            "{result:?}"
        );
        assert_eq!(
            asked,
            [Path::new("/Library/Developer/CommandLineTools/usr/bin/git")]
        );
    }

    #[test]
    fn macos_command_line_tools_present_lets_the_run_start() {
        assert!(require_command_line_tools(|_| true).is_ok());
    }

    #[test]
    fn seatbelt_env_refuses_a_toolchain_folder_holding_the_separator() -> TestResult {
        let mut sandbox = sandbox(api_key())?;
        sandbox.toolchain_dirs.push(root().join("a:b"));
        assert!(sandbox.env(&hub()).is_err());
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod launch_tests {
    use std::ffi::{OsStr, OsString};
    use std::io::{BufRead as _, BufReader};
    use std::path::{Path, PathBuf};
    use std::process::Stdio;

    use eawf_layout::Repo;
    use eawf_layout::process::command;

    use super::{Limits, RunSandbox, Workspace, launch_run};
    use crate::Confinement;
    use crate::credential::Credential;
    use crate::env::HubEnv;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// Names the folder of the test's Run to the process that stands for the
    /// hub, and the confinement it starts the Run with.
    const HUB: [&str; 2] = ["EAWF_TEST_LAUNCH_ROOT", "EAWF_TEST_LAUNCH_JAIL"];

    const NAME: &str = "macos::launch_tests::a_worker_keeps_no_open_file_of_the_hub";

    /// The worker: it says which of the hub's descriptors 7 and 8 it has and
    /// then runs on, long after the hub is gone.
    const WORKER: &str = "if { :; } <&7; then echo open 7; fi 2>/dev/null
if { :; } >&8; then echo open 8; fi 2>/dev/null
echo looked
exec sleep 15";

    /// The process that stands for the hub is this test once more, with two
    /// descriptors that are not closed on exec: 8 is a pipe whose end this
    /// one waits for.
    #[test]
    fn a_worker_keeps_no_open_file_of_the_hub() -> TestResult {
        if let [Some(root), Some(jail)] = HUB.map(std::env::var_os) {
            return start_worker(Path::new(&root), &jail);
        }
        let root = std::env::temp_dir().join(format!("eawf-launch-{}", std::process::id()));
        std::fs::create_dir(&root)?;
        let root = root.canonicalize()?;
        let jails: &[&str] = if cfg!(feature = "jail-off") {
            &["on", "off"]
        } else {
            &["on"]
        };
        for jail in jails {
            let output = command("/bin/sh")
                .args(["-c", "exec \"$0\" \"$@\" 7</dev/null 8>&1"])
                .arg(std::env::current_exe()?)
                .args([NAME, "--exact", "--nocapture", "--test-threads", "1"])
                .envs(HUB.into_iter().zip([root.as_os_str(), OsStr::new(jail)]))
                .stdin(Stdio::null())
                .output()?;
            let text = String::from_utf8_lossy(&output.stdout);
            let worker = text
                .split("worker ")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .ok_or_else(|| format!("{jail}: no worker: {text}"))?;
            let kill = |signal: &str| command("/bin/kill").args([signal, worker]).output();
            let lives = kill("-0")?.status.success();
            let _ = kill("-9");
            assert!(lives, "{jail}: the pipe ended only with the worker: {text}");
            assert!(output.status.success(), "{jail}: {text}");
        }
        std::fs::remove_dir_all(&root)?;
        Ok(())
    }

    /// Starts the worker as the hub does, prints its process id and checks
    /// what it says of the descriptors.
    fn start_worker(root: &Path, jail: &OsStr) -> TestResult {
        let made = |name: &str| -> std::io::Result<PathBuf> {
            let folder = root.join(name);
            std::fs::create_dir_all(&folder)?;
            Ok(folder)
        };
        let sandbox = RunSandbox {
            run: "RUN-00000042".parse()?,
            run_home: made("run/home")?,
            run_tmp: made("run/tmp")?,
            proxy_port: 49_152,
            workspace: Workspace::Worktree {
                path: made(&format!("main/{}/wt", Repo::WORKTREES_DIR_REL))?,
                git_admin: made("main/.git/worktrees/wt")?,
            },
            main_checkout: made("main")?,
            toolchain_dirs: Vec::new(),
            toolchain_cache: made("cache")?,
            credential: Credential::None,
            limits: Limits { tasks_max: 1024 },
        };
        #[cfg(feature = "jail-off")]
        let confinement = if jail == "off" {
            Confinement::Off
        } else {
            Confinement::Jail
        };
        #[cfg(not(feature = "jail-off"))]
        let confinement = Confinement::Jail;
        let args = ["-c", WORKER].map(OsString::from);

        let mut worker = launch_run(
            &sandbox,
            &HubEnv::default(),
            OsStr::new("/bin/sh"),
            &args,
            confinement,
        )?;

        println!("worker {} of {}", worker.id(), jail.display());
        let printed = worker.stdout.take().ok_or("no output")?;
        let mut said = Vec::new();
        for line in BufReader::new(printed).lines() {
            said.push(line?);
            if said.last().is_some_and(|line| line == "looked") {
                break;
            }
        }
        assert_eq!(said, ["looked"]);
        Ok(())
    }
}
