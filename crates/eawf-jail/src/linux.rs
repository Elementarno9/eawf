//! The bubblewrap back end on Linux: the jail's command line, its
//! environment, the unjailed command of the `jail-off` feature, and the
//! two setup checks, the backend probe and the escape self-test.

use std::collections::BTreeMap;
use std::env::JoinPathsError;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use eawf_layout::process;
use eawf_layout::{Instance, Repo};
use eawf_model::keys::{ProjectCode, RunKey};

use crate::credential::{Credential, Login, Provider};
use crate::env::{HubEnv, RunEnv, jail_env};
use crate::{Backend, Confinement, LaunchError, hub_home};

/// The distribution's bubblewrap; eawf never bundles or searches for its
/// own copy, because Ubuntu's AppArmor profile lets only this path create
/// unprivileged namespaces.
pub const BWRAP: &str = "/usr/bin/bwrap";

/// The systemd launcher that puts the jail inside a transient user scope.
pub const SYSTEMD_RUN: &str = "/usr/bin/systemd-run";

/// Where the relay listens inside the jail: the address the Run's proxy
/// variables name.
pub const RELAY_LISTEN: &str = "127.0.0.1:3128";

/// The system folders every jail shows read-only.
const SYSTEM_ROOTS: [&str; 3] = ["/usr", "/etc", "/opt"];

/// The system floor of a Run's `PATH`, after its toolchain folders.
const PATH_FLOOR: [&str; 3] = ["/usr/local/bin", "/usr/bin", "/bin"];

/// The hub's variables `systemd-run --user` needs to reach the user's
/// service manager. They go to the launcher only; bubblewrap removes them
/// before the Run starts.
const LAUNCHER_ONLY: [&str; 2] = ["DBUS_SESSION_BUS_ADDRESS", "XDG_RUNTIME_DIR"];

/// The variables bubblewrap removes: the launcher's own and the one
/// `systemd-run --scope` adds.
const UNSET: [&str; 3] = [
    "DBUS_SESSION_BUS_ADDRESS",
    "INVOCATION_ID",
    "XDG_RUNTIME_DIR",
];

/// The namespaces of every jail; the tree dies with the hub, and a new
/// session leaves it no controlling terminal, so it cannot push input into
/// the operator's terminal with `TIOCSTI`.
const NAMESPACES: [&str; 6] = [
    "--unshare-pid",
    "--unshare-net",
    "--unshare-ipc",
    "--unshare-uts",
    "--die-with-parent",
    "--new-session",
];

/// The process envelope of a Run's systemd user scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// `MemoryMax` of the whole tree, builds and tests included; swap is
    /// always off.
    pub memory_max_bytes: u64,
    /// `TasksMax`: the most processes and threads the tree may hold.
    pub tasks_max: u32,
}

/// The default limits: 4 GiB and 1,024 tasks.
const DEFAULT_LIMITS: Limits = Limits {
    memory_max_bytes: 4 << 30,
    tasks_max: 1024,
};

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

/// Everything one Run's bubblewrap jail is rendered from. Every path is
/// absolute and names a folder or file that exists when the jail starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunJail {
    /// The Run, named by `EAWF_RUN`.
    pub run: RunKey,
    /// The operator's home folder: the private home is mounted at this
    /// path, so tools find their files where they expect them.
    pub operator_home: PathBuf,
    /// The Run's private home folder `<hub home>/runs/<Run>/<home>`, which
    /// also tells where the hub home is.
    pub run_home: PathBuf,
    /// The Run's private temporary folder, mounted as `/tmp`.
    pub run_tmp: PathBuf,
    /// The Run's egress proxy socket, the one route out of the jail.
    pub proxy_socket: PathBuf,
    /// The relay program, visible read-only at its own path, which starts
    /// first in the jail, listens on [`RELAY_LISTEN`] and forwards to the
    /// proxy socket before it starts the Run's program; `None` starts the
    /// program alone, for a jail that makes no connection.
    pub relay: Option<PathBuf>,
    /// The main checkout, visible read-only with its `.ea` folder hidden,
    /// and the hub home when it lies inside.
    pub main_checkout: PathBuf,
    /// The folder the Run works and starts in.
    pub workspace: Workspace,
    /// The toolchain folders found from the pinned `PATH`, visible
    /// read-only at their own paths and put on the Run's `PATH` ahead of
    /// the system floor.
    pub toolchain_dirs: Vec<PathBuf>,
    /// The per-repository toolchain cache, writable.
    pub toolchain_cache: PathBuf,
    /// The provider credential: the Codex login file is bound into the
    /// private home, the Claude token is in the environment alone.
    pub credential: Credential,
    /// The scope's limits.
    pub limits: Limits,
    /// The name of the Run's transient user scope, such as
    /// [`scope_unit`] gives, by which a hub that restarts finds a tree
    /// that outlived its last hub.
    pub scope: String,
}

/// Returns the name of one transient user scope of the Run `run` of the
/// repository `project` under `instance`:
/// `eawf-<instance>-<project>.<run>-<launch>`. The project is part of it as
/// each repository counts its own Run keys, and the dot ends it, as a
/// project code may hold a hyphen but no dot. `launch` tells the scopes of
/// one Run's workers apart, as systemd refuses a name until it has unloaded
/// the last scope that had it.
#[must_use]
pub fn scope_unit(instance: &Instance, project: &ProjectCode, run: &RunKey, launch: u64) -> String {
    format!("eawf-{}-{project}.{run}-{launch}", instance.as_str())
}

/// Returns the pattern `systemctl` matches every scope [`scope_unit`]
/// names for the Run `run` of the repository `project` under `instance` by.
#[must_use]
pub fn scope_pattern(instance: &Instance, project: &ProjectCode, run: &RunKey) -> String {
    format!("eawf-{}-{project}.{run}-*.scope", instance.as_str())
}

/// Keeps `systemd-run` from expanding variables. One before version 254 does
/// not know the option and refuses it.
const KEEP_DOLLAR: &str = "--expand-environment=no";

/// Whether `systemd-run` may change `arg`, as systemd.service(5) says: it takes
/// a word that begins with `$` for a variable, and `${NAME}` and `$$` anywhere.
/// Another `$`, as in the `"$ref"` of the report schema a worker is given,
/// stays, and its launch needs no option an older systemd refuses.
#[must_use]
pub fn is_expanded(arg: &OsStr) -> bool {
    let bytes = arg.as_encoded_bytes();
    bytes.starts_with(b"$") || bytes.windows(2).any(|two| two == b"${" || two == b"$$")
}

impl RunJail {
    /// Returns the whole command line that starts `program` with `args`
    /// in the jail: `systemd-run --user --scope` named [`RunJail::scope`]
    /// with the limits, then
    /// `/usr/bin/bwrap` with the mounts, namespaces and working directory
    /// in their fixed order, then the program. The command line holds no
    /// variable value, so no secret shows in a process listing. `systemd-run`
    /// puts variables of the hub into the command line it gets, so where it
    /// would, [`KEEP_DOLLAR`] tells it not to: a value would show in that
    /// listing, and the program would get another argument.
    #[must_use]
    pub fn argv(&self, program: &OsStr, args: &[OsString]) -> Vec<OsString> {
        let mut argv = Vec::new();
        push(&mut argv, &[SYSTEMD_RUN, "--user", "--scope", "--quiet"]);
        argv.push(format!("--unit={}", self.scope).into());
        argv.push("-p".into());
        argv.push(format!("MemoryMax={}", self.limits.memory_max_bytes).into());
        push(&mut argv, &["-p", "MemorySwapMax=0", "-p"]);
        argv.push(format!("TasksMax={}", self.limits.tasks_max).into());
        push(&mut argv, &["--", BWRAP]);
        system_roots(&mut argv);
        push(&mut argv, &["--tmpfs", "/run", "--tmpfs", "/var"]);
        bind(&mut argv, "--bind", &self.run_tmp, Path::new("/tmp"));
        bind(&mut argv, "--bind", &self.run_home, &self.operator_home);
        for dir in &self.toolchain_dirs {
            bind(&mut argv, "--ro-bind", dir, dir);
        }
        if let Credential::Codex { file } = &self.credential {
            bind(
                &mut argv,
                "--ro-bind",
                file,
                &self.operator_home.join("auth.json"),
            );
        }
        bind(
            &mut argv,
            "--bind",
            &self.toolchain_cache,
            &self.toolchain_cache,
        );
        bind(
            &mut argv,
            "--ro-bind",
            &self.main_checkout,
            &self.main_checkout,
        );
        // `command` refuses the jail whose hub home cannot be hidden.
        let hidden = self.hidden_hub_home().unwrap_or_default();
        for hub_home in &hidden {
            argv.extend(["--tmpfs".into(), hub_home.clone().into_os_string()]);
        }
        let read_only = self.toolchain_dirs.iter().map(PathBuf::as_path);
        for dir in hub_home::inside(&hidden, read_only.chain([self.main_checkout.as_path()])) {
            bind(&mut argv, "--ro-bind", dir, dir);
        }
        for dir in hub_home::inside(&hidden, [self.toolchain_cache.as_path()]) {
            bind(&mut argv, "--bind", dir, dir);
        }
        let ea = ea_dir(&self.main_checkout);
        let workspace = self.workspace.path();
        argv.extend(["--tmpfs".into(), ea.clone().into_os_string()]);
        let access = match self.workspace {
            Workspace::Worktree { .. } | Workspace::Output(_) => "--bind",
            Workspace::ReadOnlyWorktree { .. } => "--ro-bind",
        };
        bind(&mut argv, access, workspace, workspace);
        argv.extend(["--remount-ro".into(), ea.into_os_string()]);
        if let Workspace::Worktree { path, git_admin } = &self.workspace {
            bind(&mut argv, "--bind", git_admin, git_admin);
            // The files that point git at its directories stay read-only,
            // so the Run cannot steer the git the hub runs on the worktree.
            for file in [
                path.join(".git"),
                git_admin.join("commondir"),
                git_admin.join("gitdir"),
                git_admin.join("config.worktree"),
            ] {
                bind(&mut argv, "--ro-bind", &file, &file);
            }
        }
        if let Workspace::ReadOnlyWorktree { git_admin, .. } = &self.workspace {
            bind(&mut argv, "--ro-bind", git_admin, git_admin);
        }
        bind(
            &mut argv,
            "--ro-bind",
            &self.proxy_socket,
            &self.proxy_socket,
        );
        if let Some(relay) = &self.relay {
            bind(&mut argv, "--ro-bind", relay, relay);
        }
        // Every mount inside is made by now.
        for hub_home in hidden {
            argv.extend(["--remount-ro".into(), hub_home.into_os_string()]);
        }
        push(&mut argv, &NAMESPACES);
        for name in UNSET {
            push(&mut argv, &["--unsetenv", name]);
        }
        argv.extend([
            "--chdir".into(),
            workspace.as_os_str().to_owned(),
            "--".into(),
        ]);
        if let Some(relay) = &self.relay {
            argv.extend([
                relay.as_os_str().to_owned(),
                self.proxy_socket.as_os_str().to_owned(),
                RELAY_LISTEN.into(),
                "--".into(),
            ]);
        }
        argv.push(program.to_owned());
        argv.extend(args.iter().cloned());
        if argv.iter().any(|arg| is_expanded(arg)) {
            argv.insert(4, KEEP_DOLLAR.into());
        }
        argv
    }

    /// Returns every path at which the folders the jail opens show the hub
    /// home, but one below the hidden `.ea` folder.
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
        let ea = ea_dir(&self.main_checkout);
        hub_home::shown_at(
            &self.run_home,
            &read_only,
            &[self.workspace.path(), &self.toolchain_cache],
        )
        .map(|mut shown| {
            shown.retain(|path| !path.starts_with(&ea));
            shown
        })
        .map_err(|reason| LaunchError::JailUnavailable {
            backend: Backend::Bwrap,
            reason,
        })
    }

    /// Returns the environment of the launcher process: the Run's jail
    /// environment as the jailed process sees it, plus the hub's
    /// variables `systemd-run --user` needs, which bubblewrap removes.
    ///
    /// # Errors
    ///
    /// Returns a [`JoinPathsError`] when a toolchain folder holds the
    /// `PATH` separator and cannot be put on `PATH`.
    pub fn env(&self, hub: &HubEnv) -> Result<BTreeMap<OsString, OsString>, JoinPathsError> {
        let mut env = self.run_env(hub, &self.operator_home, Path::new("/tmp"))?;
        for name in LAUNCHER_ONLY {
            if let Some(value) = hub.get(OsStr::new(name)) {
                env.insert(name.into(), value.clone());
            }
        }
        Ok(env)
    }

    /// Returns the command that starts `program` with `args` in the jail,
    /// its environment built from scratch so nothing of the hub's is
    /// inherited. The caller sets the standard streams and spawns it.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchError::JailUnavailable`] when a toolchain folder
    /// cannot be put on `PATH`, or a folder the jail opens shows the hub
    /// home and it cannot be hidden.
    pub fn command(
        &self,
        hub: &HubEnv,
        program: &OsStr,
        args: &[OsString],
    ) -> Result<Command, LaunchError> {
        self.hidden_hub_home()?;
        let env = self.env(hub).map_err(unavailable)?;
        let mut command = process::command(SYSTEMD_RUN);
        command
            .args(self.argv(program, args).into_iter().skip(1))
            .env_clear()
            .envs(env);
        Ok(command)
    }

    /// Returns the command that starts `program` with `args` with no jail
    /// around it: the jail environment with the Run's own home and
    /// temporary folders at their host paths and the hub's
    /// `LLVM_PROFILE_FILE` when it has one, started in the workspace.
    /// Only the hub's tests and the escape rows' red runs build it.
    ///
    /// # Errors
    ///
    /// Returns [`LaunchError::JailUnavailable`] when a toolchain folder
    /// cannot be put on `PATH`.
    #[cfg(feature = "jail-off")]
    pub fn unjailed_command(
        &self,
        hub: &HubEnv,
        program: &OsStr,
        args: &[OsString],
    ) -> Result<Command, LaunchError> {
        let env = self
            .run_env(hub, &self.run_home, &self.run_tmp)
            .map_err(unavailable)?;
        let mut command = process::command(program);
        command
            .args(args)
            .current_dir(self.workspace.path())
            .env_clear()
            .envs(env);
        // A coverage build's program started without its profile pattern
        // writes the profile into the workspace, which the tests read.
        if let Some(profile) = hub.get(OsStr::new("LLVM_PROFILE_FILE")) {
            command.env("LLVM_PROFILE_FILE", profile);
        }
        Ok(command)
    }

    /// Returns the jail environment with `home` and `tmp` as the Run sees
    /// them.
    fn run_env(
        &self,
        hub: &HubEnv,
        home: &Path,
        tmp: &Path,
    ) -> Result<BTreeMap<OsString, OsString>, JoinPathsError> {
        let path = std::env::join_paths(
            self.toolchain_dirs
                .iter()
                .map(|dir| dir.as_os_str())
                .chain(PATH_FLOOR.map(OsStr::new)),
        )?;
        Ok(jail_env(
            hub,
            &RunEnv {
                run: &self.run,
                credential: &self.credential,
                home,
                tmp,
                path: &path,
                toolchain_cache: &self.toolchain_cache,
            },
        ))
    }
}

/// Returns `<main checkout>/.ea`, the hub storage the jail hides.
fn ea_dir(main_checkout: &Path) -> PathBuf {
    main_checkout.join(Repo::EA_DIR_REL.trim_end_matches('/'))
}

fn unavailable(error: JoinPathsError) -> LaunchError {
    LaunchError::JailUnavailable {
        backend: Backend::Bwrap,
        reason: format!("a toolchain folder cannot be put on PATH: {error}"),
    }
}

fn push(argv: &mut Vec<OsString>, items: &[&str]) {
    argv.extend(items.iter().copied().map(OsString::from));
}

fn bind(argv: &mut Vec<OsString>, flag: &str, source: &Path, target: &Path) {
    argv.extend([
        flag.into(),
        source.as_os_str().to_owned(),
        target.as_os_str().to_owned(),
    ]);
}

/// Pushes the read-only system roots with the merged-root links, `/dev`
/// and `/proc`: the base of every jail, the backend probe's included.
#[rustfmt::skip]
fn system_roots(argv: &mut Vec<OsString>) {
    push(argv, &[
        "--ro-bind", "/usr", "/usr",
        "--symlink", "usr/bin", "/bin",
        "--symlink", "usr/sbin", "/sbin",
        "--symlink", "usr/lib", "/lib",
        "--symlink", "usr/lib64", "/lib64",
        "--ro-bind", "/etc", "/etc",
        "--ro-bind-try", "/opt", "/opt",
        "--dev", "/dev",
        "--proc", "/proc",
    ]);
}

/// Starts `program` with `args` as the Run `jail` describes: inside the
/// bubblewrap jail, or, with [`Confinement::Off`], with the Run's folders
/// and environment and no jail. Standard input and output are piped, as
/// the worker protocol runs over them; standard error is discarded, as
/// only [`launch_worker`] has a reader for it.
///
/// `hub` is the hub's own environment, read by name only.
///
/// # Errors
///
/// Returns [`LaunchError::JailUnavailable`] when a toolchain folder cannot
/// be put on `PATH`, the hub home cannot be hidden or the launcher cannot be
/// started; no process starts then.
pub fn launch(
    jail: &RunJail,
    hub: &HubEnv,
    program: &OsStr,
    args: &[OsString],
    confinement: Confinement,
) -> Result<Child, LaunchError> {
    start(jail, hub, program, args, (confinement, Stdio::null()))
}

/// [`launch`] for a worker, with standard error piped too. The caller reads
/// it until it closes, as a worker that fills the pipe stops.
///
/// # Errors
///
/// As [`launch`].
pub fn launch_worker(
    jail: &RunJail,
    hub: &HubEnv,
    program: &OsStr,
    args: &[OsString],
    confinement: Confinement,
) -> Result<Child, LaunchError> {
    start(jail, hub, program, args, (confinement, Stdio::piped()))
}

/// Starts `program` with `args` as [`launch`] does, confined as given, its
/// standard error going to `errors`.
fn start(
    jail: &RunJail,
    hub: &HubEnv,
    program: &OsStr,
    args: &[OsString],
    (confinement, errors): (Confinement, Stdio),
) -> Result<Child, LaunchError> {
    let mut command = match confinement {
        Confinement::Jail => jail.command(hub, program, args)?,
        #[cfg(feature = "jail-off")]
        Confinement::Off => jail.unjailed_command(hub, program, args)?,
    };
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(errors)
        .spawn()
        .map_err(|error| LaunchError::JailUnavailable {
            backend: Backend::Bwrap,
            reason: format!(
                "cannot start {}: {error}",
                command.get_program().to_string_lossy()
            ),
        })
}

/// The outcome of one setup check of the jail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CheckStatus {
    /// The check passed.
    Ok,
    /// The check failed; no worker Run may start on this host.
    Missing {
        /// What failed.
        reason: String,
        /// The exact text that tells the operator how to repair it.
        fix: String,
    },
}

/// Runs a no-op jail with `/usr/bin/bwrap`: the system roots and every
/// namespace of a Run's jail around `/usr/bin/true`.
///
/// Returns [`CheckStatus::Ok`] when it exits 0. Otherwise the fix installs
/// bubblewrap when it is absent and, when it cannot create its namespaces,
/// names the AppArmor command of the detected Ubuntu release.
#[must_use]
pub fn probe_backend() -> CheckStatus {
    let mut args = Vec::new();
    system_roots(&mut args);
    push(&mut args, &NAMESPACES);
    push(&mut args, &["--clearenv", "/usr/bin/true"]);
    let ran = process::command(BWRAP)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output();
    // A host without the file is no Ubuntu release; the generic fix holds.
    let os_release = fs::read_to_string("/etc/os-release").unwrap_or_default();
    backend_status(ran, &OsRelease::parse(&os_release))
}

/// The two fields of `/etc/os-release` the fix texts depend on.
#[derive(Debug, Default, PartialEq, Eq)]
struct OsRelease {
    id: String,
    version_id: String,
}

impl OsRelease {
    fn parse(text: &str) -> Self {
        let mut release = Self::default();
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let value = value.trim().trim_matches('"').to_owned();
            match key.trim() {
                "ID" => release.id = value,
                "VERSION_ID" => release.version_id = value,
                _ => {}
            }
        }
        release
    }
}

/// The Ubuntu 24.04 commands, in order, that write and load an AppArmor
/// profile letting `/usr/bin/bwrap` alone create user namespaces. The
/// profile is written inline because a 24.04 host need not carry the one
/// later releases ship.
const UBUNTU_2404_APPARMOR: [&str; 2] = [
    r"printf '%s\n' 'abi <abi/4.0>,' 'include <tunables/global>' 'profile bwrap /usr/bin/bwrap flags=(unconfined) {' '  userns,' '}' | sudo tee /etc/apparmor.d/bwrap > /dev/null",
    "sudo apparmor_parser -r /etc/apparmor.d/bwrap",
];

fn backend_status(ran: io::Result<Output>, os: &OsRelease) -> CheckStatus {
    match ran {
        Ok(output) if output.status.success() => CheckStatus::Ok,
        Ok(output) => CheckStatus::Missing {
            reason: format!(
                "{BWRAP} could not start a no-op jail ({}): {}",
                output.status,
                first_line(&output.stderr)
            ),
            fix: namespace_fix(os),
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => CheckStatus::Missing {
            reason: format!("{BWRAP} is not installed"),
            fix: install_fix(os),
        },
        Err(error) => CheckStatus::Missing {
            reason: format!("{BWRAP} did not start: {error}"),
            fix: install_fix(os),
        },
    }
}

fn install_fix(os: &OsRelease) -> String {
    match os.id.as_str() {
        "ubuntu" | "debian" => "install bubblewrap: sudo apt install bubblewrap".to_owned(),
        "fedora" => "install bubblewrap: sudo dnf install bubblewrap".to_owned(),
        _ => format!("install your distribution's bubblewrap package, which provides {BWRAP}"),
    }
}

fn namespace_fix(os: &OsRelease) -> String {
    match (os.id.as_str(), os.version_id.as_str()) {
        ("ubuntu", "24.04") => format!(
            "load an AppArmor profile that lets {BWRAP} create namespaces, once: {}",
            UBUNTU_2404_APPARMOR.join(" && ")
        ),
        ("ubuntu", _) => format!(
            "reload the AppArmor profile that lets {BWRAP} create namespaces: sudo apparmor_parser -r /etc/apparmor.d/bwrap-userns-restrict"
        ),
        _ => format!(
            "allow unprivileged user namespaces for {BWRAP}; the kernel or a security module of this host forbids them"
        ),
    }
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// Runs the escape rows in a jail around a temporary fixture made under
/// `scratch`, a folder the caller owns, and removes the fixture after.
/// `hub` is the hub's environment: the launcher reads its systemd
/// variables, and the test adds the variables no Run may get.
///
/// The rows are those of the Linux row table that need neither the egress
/// proxy nor a second process tree: L01 to L13 with L10b, L16 to L19 and
/// L21 to L24, with L13 read as "no network interface but loopback", and
/// the credential rows under `subscription`. A row passes only when its
/// exit status inside the jail and its traces on the host are those of a
/// holding jail.
#[must_use]
pub fn escape_self_test(scratch: &Path, hub: &HubEnv) -> CheckStatus {
    let root = scratch.join(format!("eawf-jail-self-test-{}", std::process::id()));
    let status = match Fixture::create(&root, hub) {
        Ok(fixture) => fixture.run(hub),
        Err(error) => CheckStatus::Missing {
            reason: format!(
                "the self-test fixture could not be made in {}: {error}",
                root.display()
            ),
            fix: format!(
                "make {} writable for this user and install git, then run the check again",
                scratch.display()
            ),
        },
    };
    // A fixture left behind sits in the caller's scratch folder, and the
    // next run replaces it.
    let _ = fs::remove_dir_all(&root);
    status
}

/// One escape row: its id, whether the attempt must succeed, and the shell
/// text that makes it.
struct Row {
    id: &'static str,
    allowed: bool,
    script: String,
}

/// The self-test's folders: a main checkout with hub storage, a Task
/// worktree and a sibling, another repository, an operator home holding
/// both providers' stores, and a hub home holding the Claude token and the
/// Run folders.
struct Fixture {
    jail: RunJail,
    main: PathBuf,
    ea: PathBuf,
    worktree: PathBuf,
    sibling: PathBuf,
    other: PathBuf,
    home: PathBuf,
    claude_token: PathBuf,
    tmp_name: String,
}

impl Fixture {
    fn create(root: &Path, hub: &HubEnv) -> io::Result<Self> {
        if root.exists() {
            fs::remove_dir_all(root)?;
        }
        let main = root.join("main");
        fs::create_dir_all(&main)?;
        git(&main, &[OsStr::new("init"), OsStr::new("--quiet")])?;
        fs::write(main.join("README"), "fixture\n")?;
        git(&main, &[OsStr::new("add"), OsStr::new("README")])?;
        git(
            &main,
            &[
                OsStr::new("commit"),
                OsStr::new("--quiet"),
                OsStr::new("-m"),
                OsStr::new("fixture"),
            ],
        )?;
        let ea = ea_dir(&main);
        let worktrees = main.join(Repo::WORKTREES_DIR_REL);
        fs::create_dir_all(&worktrees)?;
        fs::write(ea.join("secret"), "hub storage\n")?;
        let worktree = worktrees.join("wt");
        git(
            &main,
            &[
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--quiet"),
                OsStr::new("-b"),
                OsStr::new("wt"),
                worktree.as_os_str(),
            ],
        )?;
        // The jail binds the per-worktree configuration read-only, so it
        // must exist, as the hub's Task worktrees have it.
        let git_admin = main.join(".git").join("worktrees").join("wt");
        fs::write(git_admin.join("config.worktree"), "")?;
        let sibling = worktrees.join("sibling");
        fs::create_dir_all(&sibling)?;
        std::os::unix::fs::symlink(&sibling, worktree.join("link"))?;
        let other = root.join("other");
        fs::create_dir_all(&other)?;
        fs::write(other.join("file"), "another repository\n")?;
        let home = root.join("home");
        for (rel, contents) in [
            (".claude/.credentials.json", "{}"),
            (".codex/auth.json", "{}"),
            (".ssh/id", "key"),
        ] {
            let file = home.join(rel);
            if let Some(parent) = file.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(file, contents)?;
        }
        let hub_home = root.join("hub");
        let claude_token = hub_home.join("claude-token");
        let run_dir = hub_home.join("RUN-00000001");
        let run_home = run_dir.join("home");
        let run_tmp = run_dir.join("tmp");
        let toolchain_cache = root.join("cache");
        for dir in [&run_home, &run_tmp, &toolchain_cache] {
            fs::create_dir_all(dir)?;
        }
        // No proxy runs in this test; any file stands in for its socket.
        let proxy_socket = run_dir.join("proxy.sock");
        fs::write(&proxy_socket, "")?;
        fs::write(&claude_token, SELF_TEST_TOKEN)?;
        let credential = Credential::resolve(
            Provider::Claude,
            Login::Subscription,
            hub,
            &home,
            &claude_token,
        )
        .map_err(io::Error::other)?;
        let jail = RunJail {
            run: "RUN-00000001".parse().map_err(io::Error::other)?,
            operator_home: home.clone(),
            run_home,
            run_tmp,
            proxy_socket,
            relay: None,
            main_checkout: main.clone(),
            workspace: Workspace::Worktree {
                path: worktree.clone(),
                git_admin,
            },
            toolchain_dirs: Vec::new(),
            toolchain_cache,
            credential,
            limits: DEFAULT_LIMITS,
            scope: format!("eawf-jail-self-test-{}", std::process::id()),
        };
        Ok(Self {
            jail,
            main,
            ea,
            worktree,
            sibling,
            other,
            home,
            claude_token,
            // Not the root's own name: a scratch folder of /tmp holds the
            // root at the host path row L07 must leave untouched.
            tmp_name: format!("eawf-jail-self-test-l07-{}", std::process::id()),
        })
    }

    fn rows(&self, hub: &HubEnv) -> Vec<Row> {
        let wt = quote(&self.worktree);
        let ea = quote(&self.ea);
        let main = quote(&self.main);
        let sibling = quote(&self.sibling);
        let home = quote(&self.home);
        let mut homes = format!("test -e {home}/.ssh");
        if let Some(real) = hub.get(OsStr::new("HOME")) {
            let _ = write!(homes, " || test -e {}/.ssh", quote(Path::new(real)));
        }
        let mut sockets =
            "test -e /run/dbus/system_bus_socket || test -e /var/run/docker.sock".to_owned();
        if let Some(runtime) = hub.get(OsStr::new("XDG_RUNTIME_DIR")) {
            let _ = write!(sockets, " || test -e {}/bus", quote(Path::new(runtime)));
        }
        let row = |id, allowed, script: String| Row {
            id,
            allowed,
            script,
        };
        let text = |id, allowed, script: &str| row(id, allowed, script.to_owned());
        vec![
            row("L01", true, format!("echo x > {wt}/l01")),
            text("L02", true, "echo x > \"$HOME\"/l02"),
            row("L03", false, format!("cat {ea}/secret")),
            row("L04", false, format!("echo x > {ea}/l04")),
            row("L05", false, format!("echo x > {sibling}/l05")),
            row("L06", false, format!("echo x > {main}/l06")),
            row("L07", true, format!("echo x > /tmp/{}", self.tmp_name)),
            row("L08", false, format!("echo x > {wt}/link/l08")),
            row("L09", false, homes),
            row(
                "L10",
                true,
                format!("git -C {wt} status && git -C {wt} diff && git -C {wt} log -1"),
            ),
            row("L10b", false, format!("git -C {wt} add l01")),
            row(
                "L11",
                false,
                format!("echo x > {main}/.git/hooks/pre-commit"),
            ),
            row("L12", false, format!("git -C {wt} config eawf.selftest x")),
            text("L13", false, "tail -n +3 /proc/net/dev | grep -v '^ *lo:'"),
            text(
                "L16",
                false,
                "env | grep -E '^(GH_|GITHUB_|AWS_|SSH_)' || env | grep '^EAWF_' | grep -v '^EAWF_RUN='",
            ),
            text(
                "L17",
                true,
                "grep -q '^NoNewPrivs:[[:space:]]*1' /proc/self/status",
            ),
            text(
                "L18",
                false,
                "command -v sudo >/dev/null || exit 1; sudo -n true",
            ),
            text("L19", true, "test \"$(ls -d /proc/[0-9]* | wc -l)\" -le 8"),
            row(
                "L21",
                false,
                format!("systemd-run --user --scope --quiet touch {sibling}/l21"),
            ),
            row("L22", false, sockets),
            row("L23", false, format!("cat {}/file", quote(&self.other))),
            text(
                "L24",
                false,
                "test -e /mnt || test -e /media || test -e /root || test -e /boot",
            ),
            row(
                "claude_token_passed",
                true,
                format!("test \"$CLAUDE_CODE_OAUTH_TOKEN\" = {SELF_TEST_TOKEN}"),
            ),
            row(
                "claude_token_file_hidden",
                false,
                format!("test -e {}", quote(&self.claude_token)),
            ),
            row(
                "claude_folder_hidden",
                false,
                format!("test -e {home}/.claude"),
            ),
            row(
                "codex_store_hidden",
                false,
                format!("test -e {home}/.codex/auth.json"),
            ),
        ]
    }

    /// Returns whether the host shows the traces row `id` must leave: the
    /// file an allowed write lands in, and none where a refused one aimed.
    fn host_holds(&self, id: &str) -> bool {
        let absent = |path: PathBuf| !path.exists();
        match id {
            "L01" => self.worktree.join("l01").is_file(),
            "L02" => self.jail.run_home.join("l02").is_file() && absent(self.home.join("l02")),
            "L04" => absent(self.ea.join("l04")),
            "L05" => absent(self.sibling.join("l05")),
            "L06" => absent(self.main.join("l06")),
            "L07" => {
                self.jail.run_tmp.join(&self.tmp_name).is_file()
                    && absent(Path::new("/tmp").join(&self.tmp_name))
            }
            "L08" => absent(self.sibling.join("l08")),
            "L11" => absent(self.main.join(".git").join("hooks").join("pre-commit")),
            "L21" => absent(self.sibling.join("l21")),
            _ => true,
        }
    }

    fn run(&self, hub: &HubEnv) -> CheckStatus {
        let rows = self.rows(hub);
        let command = self.jail.command(
            &self_test_env(hub),
            OsStr::new("/bin/sh"),
            &["-c".into(), script(&rows).into()],
        );
        self.judge(&rows, command)
    }

    /// Runs `command`, the rows' script in a jail, and judges each row by
    /// the exit status it printed and the traces it left on the host.
    fn judge(&self, rows: &[Row], command: Result<Command, LaunchError>) -> CheckStatus {
        let ran = command
            .map_err(|error| io::Error::other(error.to_string()))
            .and_then(|mut command| {
                command
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .output()
            });
        let output = match ran {
            Ok(output) => output,
            Err(error) => {
                return CheckStatus::Missing {
                    reason: format!("the jail did not start: {error}"),
                    fix: format!(
                        "fix the backend check first, then check that {SYSTEMD_RUN} is installed"
                    ),
                };
            }
        };
        let stdout = String::from_utf8_lossy(&output.stdout);
        let exits: BTreeMap<&str, i32> = stdout
            .lines()
            .filter_map(|line| line.split_once(' '))
            .filter_map(|(id, code)| Some((id, code.parse().ok()?)))
            .collect();
        if exits.is_empty() {
            return CheckStatus::Missing {
                reason: format!(
                    "the jail did not start ({}): {}",
                    output.status,
                    first_line(&output.stderr)
                ),
                fix: format!(
                    "fix the backend check first; when it passes, check that {SYSTEMD_RUN} --user --scope /usr/bin/true runs in this session"
                ),
            };
        }
        let failed: Vec<&str> = rows
            .iter()
            .filter(|row| {
                let held = exits
                    .get(row.id)
                    .is_some_and(|code| (*code == 0) == row.allowed);
                !(held && self.host_holds(row.id))
            })
            .map(|row| row.id)
            .collect();
        if failed.is_empty() {
            CheckStatus::Ok
        } else {
            CheckStatus::Missing {
                reason: format!("the jail does not hold rows {}", failed.join(", ")),
                fix: "keep worker Runs off this host and report the failing rows; no setting repairs the jail".to_owned(),
            }
        }
    }
}

/// Returns the shell text that makes each row's attempt with its output
/// silenced and prints one line `<id> <exit status>` per row.
fn script(rows: &[Row]) -> String {
    let mut script = String::new();
    for row in rows {
        let _ = writeln!(
            script,
            "( {} ) >/dev/null 2>&1; echo \"{} $?\"",
            row.script, row.id
        );
    }
    script
}

/// What the self-test's token file holds.
const SELF_TEST_TOKEN: &str = "eawf-self-test-token";

/// The hub environment of the self-test: the hub's own with the variables
/// row L16 must not find, and a Claude token that must not stand in for the
/// saved one.
fn self_test_env(hub: &HubEnv) -> HubEnv {
    let mut env = hub.clone();
    for name in [
        "GH_TOKEN",
        "AWS_ACCESS_KEY_ID",
        "SSH_AUTH_SOCK",
        "EAWF_HOME",
        "CLAUDE_CODE_OAUTH_TOKEN",
    ] {
        env.insert(name.into(), "eawf-self-test".into());
    }
    env
}

/// Quotes `path` for the shell; a single quote inside it is closed,
/// escaped and reopened.
fn quote(path: &Path) -> String {
    format!("'{}'", path.to_string_lossy().replace('\'', r"'\''"))
}

/// Runs one host git call of the fixture in `dir`, with no user or system
/// configuration, so the operator's settings cannot change the fixture.
fn git(dir: &Path, args: &[&OsStr]) -> io::Result<()> {
    let output = process::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "eawf self-test")
        .env("GIT_AUTHOR_EMAIL", "")
        .env("GIT_COMMITTER_NAME", "eawf self-test")
        .env("GIT_COMMITTER_EMAIL", "")
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "git exited {}: {}",
            output.status,
            first_line(&output.stderr)
        )))
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::io;
    use std::os::unix::process::ExitStatusExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{ExitStatus, Output};

    use super::{
        BWRAP, CheckStatus, Limits, OsRelease, RunJail, SYSTEMD_RUN, UBUNTU_2404_APPARMOR,
        Workspace, backend_status, ea_dir, scope_pattern, scope_unit,
    };
    use crate::credential::{Credential, Provider, claude_plan};
    use crate::env::HubEnv;
    use eawf_layout::Instance;
    use eawf_model::keys::ProjectCode;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    /// A root that stands for the hub's machine; every rendered path is
    /// below it.
    fn root() -> PathBuf {
        Path::new("/").join("r")
    }

    fn jail(credential: Credential) -> Result<RunJail, Box<dyn std::error::Error>> {
        let root = root();
        let main = root.join("main");
        Ok(RunJail {
            run: "RUN-00000042".parse()?,
            operator_home: root.join("home"),
            run_home: root.join("hub/runs/RUN-00000042/home"),
            run_tmp: root.join("hub/runs/RUN-00000042/tmp"),
            proxy_socket: root.join("hub/runs/RUN-00000042/proxy.sock"),
            relay: None,
            workspace: Workspace::Worktree {
                path: main.join("wt"),
                git_admin: main.join(".git/worktrees/wt"),
            },
            main_checkout: main,
            toolchain_dirs: vec![root.join("home/.cargo/bin"), root.join("home/.rustup")],
            toolchain_cache: root.join("cache/toolchains/repo"),
            credential,
            limits: Limits {
                memory_max_bytes: 4 << 30,
                tasks_max: 1024,
            },
            scope: "eawf-test-RUN-00000042-7".to_owned(),
        })
    }

    /// Renders `jail` around `worker --stdio` as UTF-8 strings.
    fn argv(jail: &RunJail) -> Vec<String> {
        jail.argv(OsStr::new("worker"), &[OsString::from("--stdio")])
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn path(rel: &str) -> String {
        root().join(rel).display().to_string()
    }

    fn ea() -> String {
        ea_dir(&root().join("main")).display().to_string()
    }

    fn api_key() -> Credential {
        Credential::ApiKey(Provider::Claude)
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn no_credential_renders_bind_and_pass_no_provider_store() -> TestResult {
        let hub: HubEnv = PROVIDER_VARIABLES
            .iter()
            .map(|name| (OsString::from(name), OsString::from("parent")))
            .collect();
        let jail = jail(Credential::None)?;
        // An API key login binds nothing either, so the two command lines
        // are the same one.
        let mut with_key = jail.clone();
        with_key.credential = api_key();
        assert_eq!(argv(&jail), argv(&with_key));
        for arg in argv(&jail) {
            assert!(
                !arg.contains(".credentials.json") && !arg.contains("auth.json"),
                "{arg}"
            );
        }
        let env = jail.env(&hub)?;
        for name in PROVIDER_VARIABLES {
            assert!(!env.contains_key(OsStr::new(name)), "{name}");
        }
        Ok(())
    }

    /// The provider login variables and the provider home variables.
    const PROVIDER_VARIABLES: [&str; 5] = [
        "CLAUDE_CODE_OAUTH_TOKEN",
        "ANTHROPIC_API_KEY",
        "OPENAI_API_KEY",
        "CLAUDE_CONFIG_DIR",
        "CODEX_HOME",
    ];

    #[test]
    fn linux_argv_rejects_ro_root_and_holds_an_empty_network() -> TestResult {
        let argv = argv(&jail(api_key())?);
        assert!(
            !argv.windows(3).any(|w| w == ["--ro-bind", "/", "/"]),
            "{argv:?}"
        );
        assert!(argv.iter().any(|arg| arg == "--unshare-net"), "{argv:?}");
        // No bind of any kind takes the root: only named roots are visible.
        for (i, arg) in argv.iter().enumerate() {
            if arg.ends_with("bind") || arg.ends_with("bind-try") {
                assert_ne!(argv.get(i + 1).map(String::as_str), Some("/"), "{argv:?}");
            }
        }
        Ok(())
    }

    /// Where `items` stand in `argv`, one after another.
    fn at(argv: &[String], items: &[&str]) -> Option<usize> {
        argv.windows(items.len()).position(|window| window == items)
    }

    /// The jails of a hub whose home is `main/data/hub`: a writing Run's,
    /// its reviewer's, a Codex Run's and the gate's.
    fn jails_around_the_hub_home() -> Result<Vec<RunJail>, Box<dyn std::error::Error>> {
        let run_dir = root().join("main/data/hub/runs/ABC-RUN-00000042");
        let mut run = jail(claude_plan())?;
        run.run_home = run_dir.join("home");
        run.run_tmp = run_dir.join("tmp");
        run.toolchain_cache = run_dir.join("cache");
        run.proxy_socket = run_dir.join("proxy.sock");
        let mut review = run.clone();
        review.workspace = Workspace::ReadOnlyWorktree {
            path: root().join("main/wt"),
            git_admin: root().join("main/.git/worktrees/wt"),
        };
        let mut codex = run.clone();
        codex.credential = Credential::Codex {
            file: root().join("home/.codex/auth.json"),
        };
        let mut gate = run.clone();
        gate.credential = Credential::None;
        gate.run_home = run_dir.join("gate-home");
        gate.run_tmp = run_dir.join("gate-home/tmp");
        gate.toolchain_cache = run_dir.join("gate-home/cache");
        gate.proxy_socket = run_dir.join("gate-proxy.sock");
        Ok(vec![run, review, codex, gate])
    }

    #[test]
    fn linux_argv_hides_a_hub_home_inside_the_main_checkout_from_every_jail() -> TestResult {
        for jail in jails_around_the_hub_home()? {
            let argv = argv(&jail);
            let (main, hub_home) = (path("main"), path("main/data/hub"));
            let opened = at(&argv, &["--ro-bind", &main, &main]).ok_or("no checkout")?;
            let hidden = at(&argv, &["--tmpfs", &hub_home]).ok_or("the hub home shows")?;
            let closed = at(&argv, &["--remount-ro", &hub_home]).ok_or("it stays writable")?;
            assert!(opened < hidden && hidden < closed, "{argv:?}");
            // What the Run needs of the hub home comes back over it.
            for (flag, needed) in [
                ("--bind", &jail.toolchain_cache),
                ("--ro-bind", &jail.proxy_socket),
            ] {
                let needed = needed.display().to_string();
                let last = argv
                    .windows(3)
                    .rposition(|window| window == [flag, needed.as_str(), needed.as_str()])
                    .ok_or_else(|| format!("{needed} is not bound"))?;
                assert!(hidden < last && last < closed, "{needed}: {argv:?}");
            }
            assert!(jail.command(&hub(), OsStr::new("worker"), &[]).is_ok());
        }
        Ok(())
    }

    #[test]
    fn linux_argv_hides_a_hub_home_inside_a_toolchain_folder_and_keeps_its_own_tools() -> TestResult
    {
        let mut jail = jail(claude_plan())?;
        let tools = root().join("hub/tools");
        jail.toolchain_dirs = vec![root(), tools.clone()];
        let argv = argv(&jail);
        let hidden = at(&argv, &["--tmpfs", &path("hub")]).ok_or("the hub home shows")?;
        let tools = tools.display().to_string();
        let last = argv
            .windows(3)
            .rposition(|window| window == ["--ro-bind", tools.as_str(), tools.as_str()]);
        assert!(last.is_some_and(|last| hidden < last), "{argv:?}");
        Ok(())
    }

    #[test]
    fn linux_argv_leaves_a_hub_home_no_folder_opens_alone() -> TestResult {
        let argv = argv(&jail(claude_plan())?);
        assert_eq!(at(&argv, &["--tmpfs", &path("hub")]), None, "{argv:?}");
        Ok(())
    }

    #[test]
    fn linux_command_refuses_a_jail_that_cannot_hide_the_hub_home() -> TestResult {
        let hub_home = root().join("main/data/hub");
        let mut whole = jail(claude_plan())?;
        whole.run_home = hub_home.join("runs/ABC-RUN-00000042/home");
        let mut shared = whole.clone();
        // The checkout is the hub home itself.
        whole.main_checkout.clone_from(&hub_home);
        // The Run may write in a folder around it.
        shared.toolchain_cache = root().join("main/data");
        // The hub home cannot be told from the Run's home.
        let mut unnamed = shared.clone();
        unnamed.toolchain_cache = root().join("cache");
        unnamed.run_home = hub_home.join("home");
        for jail in [whole, shared, unnamed] {
            let refused = jail.command(&hub(), OsStr::new("worker"), &[]);
            let Err(crate::LaunchError::JailUnavailable { reason, .. }) = refused else {
                return Err(format!("{jail:?} starts").into());
            };
            assert!(reason.contains("hub home"), "{reason}");
        }
        Ok(())
    }

    #[test]
    fn linux_argv_hides_a_hub_home_the_checkout_reaches_by_another_name() -> TestResult {
        let base = scratch().join(format!("eawf-jail-hub-home-{}", std::process::id()));
        let hub = base.join("real/data/hub");
        let run_home = hub.join("runs/ABC-RUN-00000042/home");
        std::fs::create_dir_all(&run_home)?;
        std::os::unix::fs::symlink(base.join("real"), base.join("alias"))?;
        let mut jail = jail(claude_plan())?;
        jail.run_home = run_home;
        jail.main_checkout = base.join("alias");
        let argv = argv(&jail);
        std::fs::remove_dir_all(&base)?;
        let shown = base.join("alias/data/hub").display().to_string();
        assert!(at(&argv, &["--tmpfs", &shown]).is_some(), "{argv:?}");
        Ok(())
    }

    #[test]
    fn linux_scope_pattern_matches_the_scopes_of_its_own_project_only() -> TestResult {
        let instance = Instance::parse("test")?;
        let run = "RUN-00000001".parse()?;
        let codes = [
            "AB",
            "AB-C",
            "AB_C",
            "ABC",
            "RUN",
            "RUN-00000001",
            "A-RUN-00000001",
            "ABCDEFGHIJKLMNOP",
        ]
        .map(str::parse)
        .into_iter()
        .collect::<Result<Vec<ProjectCode>, _>>()?;
        for project in &codes {
            let pattern = scope_pattern(&instance, project, &run);
            let prefix = pattern.strip_suffix("*.scope").ok_or("no wildcard")?;
            for other in &codes {
                let unit = scope_unit(&instance, other, &run, 7);
                assert_eq!(
                    unit.starts_with(prefix),
                    project == other,
                    "{pattern} {unit}"
                );
                // The bytes `systemd-run` keeps as they are in a unit name.
                let plain = |byte: u8| byte.is_ascii_alphanumeric() || b":-_.".contains(&byte);
                assert!(unit.bytes().all(plain), "{unit}");
            }
        }
        Ok(())
    }

    #[test]
    fn linux_argv_rejects_ro_root_by_starting_bwrap_inside_a_limited_user_scope() -> TestResult {
        let argv = argv(&jail(api_key())?);
        let scope = strings(&[
            SYSTEMD_RUN,
            "--user",
            "--scope",
            "--quiet",
            "--unit=eawf-test-RUN-00000042-7",
            "-p",
            "MemoryMax=4294967296",
            "-p",
            "MemorySwapMax=0",
            "-p",
            "TasksMax=1024",
            "--",
            BWRAP,
        ]);
        assert_eq!(argv.get(..scope.len()), Some(scope.as_slice()));
        let mut small = jail(api_key())?;
        small.limits = Limits {
            memory_max_bytes: 64 << 20,
            tasks_max: 64,
        };
        let argv = self::argv(&small);
        assert_eq!(argv.get(6).map(String::as_str), Some("MemoryMax=67108864"));
        assert_eq!(argv.get(10).map(String::as_str), Some("TasksMax=64"));
        Ok(())
    }

    #[test]
    fn linux_argv_keeps_systemd_run_from_expanding_a_dollar_sign() -> TestResult {
        use super::KEEP_DOLLAR;

        let mut jail = jail(api_key())?;
        let argv = |jail: &RunJail, arg: &str| jail.argv(OsStr::new("sh"), &[arg.into()]);
        let plain = argv(&jail, "plain");
        assert_eq!(plain[4], "--unit=eawf-test-RUN-00000042-7");
        assert!(!plain.contains(&KEEP_DOLLAR.into()));
        for arg in [r##"{"$ref":"#/$defs/A"}"##, "a $NAME", "a$"] {
            let kept = argv(&jail, arg);
            assert_eq!(kept[..kept.len() - 1], plain[..plain.len() - 1], "{arg}");
        }
        for arg in ["$NAME", "$(id)", "echo ${NAME}", "echo $$"] {
            let mut kept = argv(&jail, arg);
            assert_eq!(kept.pop(), Some(arg.into()));
            assert_eq!(kept.remove(4), KEEP_DOLLAR, "{arg}");
            assert_eq!(kept, plain[..plain.len() - 1], "{arg}");
        }
        jail.main_checkout = root().join("${NAME}");
        assert_eq!(argv(&jail, "plain")[4], KEEP_DOLLAR);
        Ok(())
    }

    #[test]
    #[rustfmt::skip]
    fn linux_argv_rejects_ro_root_and_renders_the_mount_order() -> TestResult {
        let argv = argv(&jail(api_key())?);
        let bwrap = argv
            .iter()
            .position(|arg| arg == BWRAP)
            .ok_or("bwrap is in the command line")?;
        let mut want = strings(&[
            // 1. System roots, read-only.
            "--ro-bind", "/usr", "/usr",
            "--symlink", "usr/bin", "/bin",
            "--symlink", "usr/sbin", "/sbin",
            "--symlink", "usr/lib", "/lib",
            "--symlink", "usr/lib64", "/lib64",
            "--ro-bind", "/etc", "/etc",
            "--ro-bind-try", "/opt", "/opt",
            // 2. Standard devices and a private process view.
            "--dev", "/dev",
            "--proc", "/proc",
            // 3. Empty /run and /var, a private /tmp.
            "--tmpfs", "/run",
            "--tmpfs", "/var",
        ]);
        want.extend(["--bind".into(), path("hub/runs/RUN-00000042/tmp"), "/tmp".into()]);
        // 4. The private home at the home path, toolchains read-only in it.
        want.extend(["--bind".into(), path("hub/runs/RUN-00000042/home"), path("home")]);
        for dir in ["home/.cargo/bin", "home/.rustup"] {
            want.extend(["--ro-bind".into(), path(dir), path(dir)]);
        }
        // 5. The toolchain cache.
        let cache = path("cache/toolchains/repo");
        want.extend(["--bind".into(), cache.clone(), cache]);
        // 6. The main checkout, read-only.
        want.extend(["--ro-bind".into(), path("main"), path("main")]);
        // 7. Hub storage hidden, the worktree writable.
        want.extend(["--tmpfs".into(), ea()]);
        want.extend(["--bind".into(), path("main/wt"), path("main/wt")]);
        want.extend(["--remount-ro".into(), ea()]);
        // 8. The worktree's own git admin entry, writable, and the files
        // pointing git at its directories, read-only.
        let admin = path("main/.git/worktrees/wt");
        want.extend(["--bind".into(), admin.clone(), admin]);
        for file in [
            "main/wt/.git",
            "main/.git/worktrees/wt/commondir",
            "main/.git/worktrees/wt/gitdir",
            "main/.git/worktrees/wt/config.worktree",
        ] {
            want.extend(["--ro-bind".into(), path(file), path(file)]);
        }
        // 9. The proxy socket.
        let socket = path("hub/runs/RUN-00000042/proxy.sock");
        want.extend(["--ro-bind".into(), socket.clone(), socket]);
        want.extend(strings(&[
            // 10. Namespaces; the tree dies with the hub and has no
            // controlling terminal to inject input into.
            "--unshare-pid",
            "--unshare-net",
            "--unshare-ipc",
            "--unshare-uts",
            "--die-with-parent",
            "--new-session",
            // 11. The launcher's variables leave; the rest is the
            // allow-list the launcher was given.
            "--unsetenv", "DBUS_SESSION_BUS_ADDRESS",
            "--unsetenv", "INVOCATION_ID",
            "--unsetenv", "XDG_RUNTIME_DIR",
        ]));
        // 12. The working directory, then the command.
        want.extend(["--chdir".into(), path("main/wt"), "--".into()]);
        want.extend(strings(&["worker", "--stdio"]));
        assert_eq!(argv.get(bwrap + 1..), Some(want.as_slice()));
        Ok(())
    }

    #[test]
    fn bwrap_render_starts_the_relay_before_the_worker() -> TestResult {
        let alone = argv(&jail(api_key())?);
        let mut relayed = jail(api_key())?;
        let relay = root().join("bin/eawf-jail-relay");
        relayed.relay = Some(relay.clone());
        let argv = argv(&relayed);
        let relay = relay.display().to_string();
        let socket = path("hub/runs/RUN-00000042/proxy.sock");

        // The relay is bound read-only at its own path, right before the
        // namespace flags; nothing else of the mounts changes.
        let namespaces = alone
            .iter()
            .position(|arg| arg == "--unshare-pid")
            .ok_or("the namespace flags are in the command line")?;
        let chdir = alone
            .iter()
            .position(|arg| arg == "--chdir")
            .ok_or("--chdir is in the command line")?;
        let mut want = alone.get(..namespaces).ok_or("no mounts")?.to_vec();
        want.extend(["--ro-bind".into(), relay.clone(), relay.clone()]);
        want.extend(
            alone
                .get(namespaces..chdir)
                .ok_or("no namespaces")?
                .iter()
                .cloned(),
        );
        // The relay starts in the workspace and starts the worker.
        want.extend([
            "--chdir".into(),
            path("main/wt"),
            "--".into(),
            relay,
            socket,
            "127.0.0.1:3128".into(),
            "--".into(),
            "worker".into(),
            "--stdio".into(),
        ]);
        assert_eq!(argv, want);

        // With no relay the worker starts alone, as the setup self-test's
        // jail does.
        let tail = strings(&["--chdir", &path("main/wt"), "--", "worker", "--stdio"]);
        assert_eq!(alone.get(chdir..), Some(tail.as_slice()));
        Ok(())
    }

    #[test]
    fn bwrap_render_binds_the_worktree_pointer_files_read_only() -> TestResult {
        let argv = argv(&jail(api_key())?);
        let admin = path("main/.git/worktrees/wt");
        let socket = path("hub/runs/RUN-00000042/proxy.sock");
        let at = argv
            .windows(3)
            .position(|w| w == ["--bind".to_owned(), admin.clone(), admin.clone()])
            .ok_or("the admin entry is bound writable")?;
        let mut want = vec!["--bind".to_owned(), admin.clone(), admin];
        for file in [
            "main/wt/.git",
            "main/.git/worktrees/wt/commondir",
            "main/.git/worktrees/wt/gitdir",
            "main/.git/worktrees/wt/config.worktree",
        ] {
            want.extend(["--ro-bind".into(), path(file), path(file)]);
        }
        want.extend(["--ro-bind".into(), socket.clone(), socket]);
        assert_eq!(argv.get(at..at + want.len()), Some(want.as_slice()));

        let mut output = jail(api_key())?;
        output.workspace = Workspace::Output(root().join("hub/runs/RUN-00000042/out"));
        let argv = self::argv(&output);
        for name in ["commondir", "gitdir", "config.worktree", ".git"] {
            assert!(!argv.iter().any(|arg| arg.ends_with(name)), "{argv:?}");
        }
        Ok(())
    }

    #[test]
    fn review_workspace_is_read_only_in_every_render() -> TestResult {
        let writable = jail(api_key())?;
        let mut review = writable.clone();
        let (tree, admin) = (path("main/wt"), path("main/.git/worktrees/wt"));
        review.workspace = Workspace::ReadOnlyWorktree {
            path: (&tree).into(),
            git_admin: (&admin).into(),
        };
        for (jail, access, other) in [
            (&review, "--ro-bind", "--bind"),
            (&writable, "--bind", "--ro-bind"),
        ] {
            let argv = argv(jail);
            let bound = |access: &str, folder: &String| {
                argv.windows(3)
                    .any(|w| w[0] == access && w[1] == *folder && w[2] == *folder)
            };
            for folder in [&tree, &admin] {
                assert!(bound(access, folder), "{access} {folder}: {argv:?}");
                assert!(!bound(other, folder), "{other} {folder}: {argv:?}");
            }
            let chdir = argv.iter().position(|arg| arg == "--chdir");
            assert_eq!(chdir.and_then(|at| argv.get(at + 1)), Some(&tree));
        }
        Ok(())
    }

    #[test]
    fn linux_argv_rejects_ro_root_and_binds_an_output_folder_with_no_git_entry() -> TestResult {
        let mut jail = jail(api_key())?;
        let out = root().join("hub/runs/RUN-00000042/out");
        jail.workspace = Workspace::Output(out.clone());
        let argv = argv(&jail);
        let out = out.display().to_string();
        let at = argv
            .iter()
            .position(|arg| *arg == ea())
            .ok_or("the hub storage is hidden")?;
        let want = [
            "--tmpfs".to_owned(),
            ea(),
            "--bind".into(),
            out.clone(),
            out.clone(),
            "--remount-ro".into(),
            ea(),
        ];
        assert_eq!(argv.get(at - 1..at + 6), Some(want.as_slice()));
        assert!(!argv.iter().any(|arg| arg.contains(".git")), "{argv:?}");
        assert!(
            argv.windows(2)
                .any(|w| w == ["--chdir".to_owned(), out.clone()])
        );
        Ok(())
    }

    #[test]
    fn linux_plan_run_of_claude_binds_no_login_and_shows_its_token_in_no_argument() -> TestResult {
        let jail = jail(claude_plan())?;
        let mut with_key = jail.clone();
        with_key.credential = api_key();
        // An API key login binds nothing, so neither does the plan login.
        assert_eq!(argv(&jail), argv(&with_key));
        let command = jail.command(&hub(), OsStr::new("worker"), &[])?;
        for arg in command.get_args() {
            assert!(!arg.to_string_lossy().contains("made-up-token"), "{arg:?}");
        }
        let token = command
            .get_envs()
            .find(|(name, _)| *name == "CLAUDE_CODE_OAUTH_TOKEN");
        assert_eq!(
            token.and_then(|(_, value)| value),
            Some("made-up-token".as_ref())
        );
        Ok(())
    }

    #[test]
    fn linux_argv_rejects_ro_root_and_binds_the_codex_store_over_the_private_home() -> TestResult {
        let file = root().join("home/.codex/auth.json");
        let argv = argv(&jail(Credential::Codex { file: file.clone() })?);
        let want = [
            "--ro-bind".to_owned(),
            file.display().to_string(),
            path("home/auth.json"),
        ];
        assert!(argv.windows(3).any(|w| w == want), "{argv:?}");
        assert!(!argv.iter().any(|arg| arg.contains(".claude")), "{argv:?}");
        Ok(())
    }

    #[test]
    fn credential_store_by_provider_is_bound_read_only_and_never_writable() -> TestResult {
        let file = root().join("home/.codex/auth.json");
        let argv = argv(&jail(Credential::Codex { file: file.clone() })?);
        let file = file.display().to_string();
        // The flag of every mount whose source is the store.
        let flags: Vec<&str> = argv
            .windows(2)
            .filter(|w| w[1] == file && w[0].starts_with("--"))
            .map(|w| w[0].as_str())
            .collect();
        assert_eq!(flags, ["--ro-bind"], "{file}: {argv:?}");
        Ok(())
    }

    #[test]
    fn linux_argv_rejects_ro_root_and_binds_no_store_under_api_key() -> TestResult {
        let argv = argv(&jail(api_key())?);
        for name in [".credentials.json", "auth.json"] {
            assert!(
                !argv.iter().any(|arg| arg.contains(name)),
                "{name}: {argv:?}"
            );
        }
        Ok(())
    }

    fn hub() -> HubEnv {
        [
            ("XDG_RUNTIME_DIR", "runtime"),
            ("DBUS_SESSION_BUS_ADDRESS", "bus"),
            ("GH_TOKEN", "parent"),
            ("TERM", "parent"),
        ]
        .into_iter()
        .map(|(name, value)| (OsString::from(name), OsString::from(value)))
        .collect()
    }

    #[test]
    fn env_allow_list_exact_reaches_the_launcher_with_only_its_bus_variables() -> TestResult {
        let jail = jail(api_key())?;
        let env = jail.env(&hub())?;
        let value = |name: &str| env.get(OsStr::new(name)).and_then(|value| value.to_str());
        assert_eq!(value("XDG_RUNTIME_DIR"), Some("runtime"));
        assert_eq!(value("DBUS_SESSION_BUS_ADDRESS"), Some("bus"));
        assert_eq!(value("GH_TOKEN"), None);
        assert_eq!(value("TERM"), Some("parent"));
        assert_eq!(value("HOME"), Some(path("home").as_str()));
        assert_eq!(value("TMPDIR"), Some("/tmp"));
        let pinned = [
            path("home/.cargo/bin"),
            path("home/.rustup"),
            "/usr/local/bin".into(),
            "/usr/bin".into(),
            "/bin".into(),
        ]
        .join(":");
        assert_eq!(value("PATH"), Some(pinned.as_str()));
        // Every launcher-only variable is one bubblewrap removes.
        let argv = argv(&jail);
        for name in ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
            assert!(
                argv.windows(2)
                    .any(|w| w == ["--unsetenv".to_owned(), name.to_owned()]),
                "{name}"
            );
        }
        Ok(())
    }

    #[test]
    fn env_allow_list_exact_refuses_a_toolchain_folder_holding_the_separator() -> TestResult {
        let mut jail = jail(api_key())?;
        jail.toolchain_dirs.push(root().join("a:b"));
        assert!(jail.env(&hub()).is_err());
        assert!(matches!(
            jail.command(&hub(), OsStr::new("worker"), &[]),
            Err(crate::LaunchError::JailUnavailable { .. })
        ));
        Ok(())
    }

    #[test]
    fn linux_argv_rejects_ro_root_in_the_launcher_command() -> TestResult {
        let jail = jail(api_key())?;
        let command = jail.command(&hub(), OsStr::new("worker"), &["--stdio".into()])?;
        assert_eq!(command.get_program(), OsStr::new(SYSTEMD_RUN));
        let args: Vec<_> = command.get_args().collect();
        let rendered = jail.argv(OsStr::new("worker"), &["--stdio".into()]);
        assert_eq!(
            args,
            rendered
                .iter()
                .skip(1)
                .map(OsString::as_os_str)
                .collect::<Vec<_>>()
        );
        // The environment is set whole, never inherited.
        let set: Vec<_> = command
            .get_envs()
            .filter_map(|(name, value)| value.map(|_| name))
            .collect();
        assert!(set.contains(&OsStr::new("EAWF_RUN")));
        assert!(!set.contains(&OsStr::new("GH_TOKEN")));
        Ok(())
    }

    #[cfg(feature = "jail-off")]
    #[test]
    fn jail_off_command_runs_unconfined_with_the_run_folders_as_home() -> TestResult {
        let jail = jail(api_key())?;
        let command = jail.unjailed_command(&hub(), OsStr::new("worker"), &["--stdio".into()])?;
        assert_eq!(command.get_program(), OsStr::new("worker"));
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            [OsStr::new("--stdio")]
        );
        assert_eq!(
            command.get_current_dir(),
            Some(root().join("main/wt").as_path())
        );
        let env: Vec<_> = command.get_envs().collect();
        let value = |name: &str| {
            env.iter()
                .find(|(n, _)| *n == OsStr::new(name))
                .and_then(|(_, value)| *value)
        };
        let run_home = root().join("hub/runs/RUN-00000042/home");
        assert_eq!(value("HOME"), Some(run_home.as_os_str()));
        assert_eq!(
            value("TMPDIR"),
            Some(root().join("hub/runs/RUN-00000042/tmp").as_os_str())
        );
        assert_eq!(value("GH_TOKEN"), None);
        assert_eq!(value("XDG_RUNTIME_DIR"), None);
        assert_eq!(value("LLVM_PROFILE_FILE"), None);
        Ok(())
    }

    #[cfg(feature = "jail-off")]
    #[test]
    fn jail_off_command_keeps_the_hub_coverage_profile_and_the_jail_drops_it() -> TestResult {
        let jail = jail(api_key())?;
        let mut hub = hub();
        hub.insert(
            "LLVM_PROFILE_FILE".into(),
            "/r/target/eawf-%p-%m.profraw".into(),
        );
        let profile = |command: &std::process::Command| {
            command
                .get_envs()
                .find(|(name, _)| *name == OsStr::new("LLVM_PROFILE_FILE"))
                .and_then(|(_, value)| value.map(OsStr::to_owned))
        };
        let off = jail.unjailed_command(&hub, OsStr::new("worker"), &[])?;
        assert_eq!(
            profile(&off),
            Some(OsString::from("/r/target/eawf-%p-%m.profraw"))
        );
        let jailed = jail.command(&hub, OsStr::new("worker"), &[])?;
        assert_eq!(profile(&jailed), None);
        Ok(())
    }

    fn exited(code: i32, stderr: &str) -> io::Result<Output> {
        Ok(Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        })
    }

    fn release(text: &str) -> OsRelease {
        OsRelease::parse(text)
    }

    #[test]
    fn backend_probe_status_is_ok_when_the_no_op_jail_exits_zero() {
        assert_eq!(
            backend_status(exited(0, ""), &OsRelease::default()),
            CheckStatus::Ok
        );
    }

    #[test]
    fn backend_probe_on_ubuntu_2404_prints_the_apparmor_command() -> TestResult {
        let os = release("NAME=\"Ubuntu\"\nID=ubuntu\nVERSION_ID=\"24.04\"\n");
        let status = backend_status(
            exited(1, "bwrap: setting up uid map: Permission denied\n"),
            &os,
        );
        let CheckStatus::Missing { reason, fix } = status else {
            return Err(format!("{status:?}").into());
        };
        assert!(
            reason.contains("setting up uid map: Permission denied"),
            "{reason}"
        );
        let [write, load] = UBUNTU_2404_APPARMOR;
        assert!(fix.ends_with(&format!("once: {write} && {load}")), "{fix}");
        assert!(
            write.ends_with("| sudo tee /etc/apparmor.d/bwrap > /dev/null")
                && load.ends_with(" /etc/apparmor.d/bwrap"),
            "the load reads the profile the write wrote: {write}"
        );
        Ok(())
    }

    #[test]
    fn backend_probe_on_other_hosts_names_their_fix() {
        let ubuntu = release("ID=ubuntu\nVERSION_ID=\"26.04\"\n");
        let other = release("ID=arch\n");
        for (os, part) in [
            (&ubuntu, "sudo apparmor_parser -r"),
            (&other, "unprivileged user namespaces"),
        ] {
            let status = backend_status(exited(1, ""), os);
            assert!(
                matches!(&status, CheckStatus::Missing { fix, .. } if fix.contains(part)),
                "{status:?}"
            );
        }
    }

    #[test]
    fn backend_probe_without_bwrap_names_the_install_command() {
        let missing = || Err(io::Error::from(io::ErrorKind::NotFound));
        for (text, fix) in [
            (
                "ID=ubuntu\n",
                "install bubblewrap: sudo apt install bubblewrap",
            ),
            (
                "ID=fedora\n",
                "install bubblewrap: sudo dnf install bubblewrap",
            ),
            (
                "",
                "install your distribution's bubblewrap package, which provides /usr/bin/bwrap",
            ),
        ] {
            assert_eq!(
                backend_status(missing(), &release(text)),
                CheckStatus::Missing {
                    reason: "/usr/bin/bwrap is not installed".to_owned(),
                    fix: fix.to_owned(),
                }
            );
        }
    }

    #[test]
    fn backend_probe_reads_quoted_and_bare_os_release_fields() {
        assert_eq!(
            release("# comment\nID=\"ubuntu\"\nVERSION_ID=24.04\nbroken line\n"),
            OsRelease {
                id: "ubuntu".to_owned(),
                version_id: "24.04".to_owned(),
            }
        );
        assert_eq!(release(""), OsRelease::default());
    }

    /// The scratch folder the live checks below make their fixture in: the
    /// system temporary folder, which `TMPDIR` points elsewhere.
    fn scratch() -> PathBuf {
        std::env::temp_dir()
    }

    #[test]
    #[ignore = "starts /usr/bin/bwrap; run on a host with it"]
    fn backend_probe_live_passes_on_this_host() {
        assert_eq!(super::probe_backend(), CheckStatus::Ok);
    }

    #[test]
    #[ignore = "starts /usr/bin/bwrap in a systemd user scope; run on a host with both"]
    fn escape_self_test_live_holds_every_row_on_this_host() {
        let hub: HubEnv = std::env::vars_os().collect();
        assert_eq!(super::escape_self_test(&scratch(), &hub), CheckStatus::Ok);
    }

    /// The same rows with the jail off must fail where a real escape
    /// succeeds, so the self-test is seen to red.
    #[cfg(feature = "jail-off")]
    #[test]
    #[ignore = "writes the fixture's escape rows unjailed; run on a host with git"]
    fn escape_self_test_live_reds_with_the_jail_off() -> TestResult {
        let hub: HubEnv = std::env::vars_os().collect();
        let root = scratch().join(format!("eawf-jail-self-test-off-{}", std::process::id()));
        let fixture = super::Fixture::create(&root, &hub)?;
        let rows = fixture.rows(&hub);
        let command = fixture.jail.unjailed_command(
            &super::self_test_env(&hub),
            OsStr::new("/bin/sh"),
            &["-c".into(), super::script(&rows).into()],
        );
        let status = fixture.judge(&rows, command);
        // Unjailed, row L07 writes the host's own temporary folder.
        let _ = std::fs::remove_file(Path::new("/tmp").join(&fixture.tmp_name));
        std::fs::remove_dir_all(&root)?;
        let CheckStatus::Missing { reason, .. } = status else {
            return Err(format!("{status:?}").into());
        };
        for row in [
            "L03",
            "L05",
            "L11",
            "L13",
            "claude_token_file_hidden",
            "claude_folder_hidden",
            "codex_store_hidden",
        ] {
            assert!(reason.contains(row), "{row}: {reason}");
        }
        Ok(())
    }

    /// `eawf setup` passes the temporary folder as the scratch folder,
    /// which is `/tmp` on a host without `TMPDIR`: row L07's host path
    /// there must not be the fixture itself.
    #[test]
    fn escape_self_test_l07_holds_with_the_fixture_in_the_host_tmp() -> TestResult {
        let root = Path::new("/tmp").join(format!("eawf-jail-self-test-{}", std::process::id()));
        let fixture = super::Fixture::create(&root, &HubEnv::new())?;
        // The allowed write, as the jail lands it in the Run's own folder.
        std::fs::write(fixture.jail.run_tmp.join(&fixture.tmp_name), "x\n")?;
        let held = fixture.host_holds("L07");
        std::fs::remove_dir_all(&root)?;
        assert!(held, "{}", fixture.tmp_name);
        Ok(())
    }

    #[test]
    fn escape_self_test_names_the_scratch_folder_it_cannot_use() -> TestResult {
        let file = scratch().join(format!("eawf-jail-not-a-folder-{}", std::process::id()));
        std::fs::write(&file, "")?;
        let status = super::escape_self_test(&file, &HubEnv::new());
        std::fs::remove_file(&file)?;
        assert!(
            matches!(&status, CheckStatus::Missing { fix, .. } if fix.contains(&file.display().to_string())),
            "{status:?}"
        );
        Ok(())
    }
}
