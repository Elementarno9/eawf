//! Which instance a client runs as, and whether a client in a repository
//! another instance owns hands its call to that instance's binary.
//!
//! Standard library only, so the hook binary shares it: each caller parses
//! `owner.json` and `instance.json` with its own JSON reader and passes the
//! fields here.

use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::env::Env;
use crate::instance::Instance;
use crate::paths::RuntimeFile;
use crate::repo::Repo;

/// The variable a routed process carries, naming the client instance that
/// handed the call over. Set, it turns routing off, so a routed process
/// never routes again.
pub const ROUTED_VAR: &str = "EAWF_ROUTED";

/// The install record's file name in a hub home.
pub const INSTANCE_FILE: &str = "instance.json";

/// The instance of a hub home whose install record names none.
pub const TEST_INSTANCE: &str = "test";

/// The instance this build compiles in: `EAWF_BUILD_INSTANCE` at build
/// time, which the `build-release` recipe sets to `default`, else `dev`.
pub const BUILD_INSTANCE: &str = match option_env!("EAWF_BUILD_INSTANCE") {
    Some(name) => name,
    None => "dev",
};

/// Where the selected instance's name comes from: the first match of
/// [`select`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// `--instance`, `EAWF_INSTANCE` or the binary's file name gave this
    /// name.
    Named(String),
    /// `EAWF_HOME` names this hub home: the `instance` of its install
    /// record names the instance, else [`TEST_INSTANCE`].
    Home(PathBuf),
    /// Nothing named one: the instance is [`BUILD_INSTANCE`].
    Compiled,
}

/// Selects the instance a binary runs as, first match wins: `flag`, the
/// value of `--instance`; `EAWF_INSTANCE`; a `program` file stem of the
/// form `<prefix><name>`; `EAWF_HOME`; the instance compiled in.
///
/// `program` is the file stem of the running binary, such as `eawf-dev`;
/// `prefix` is the binary's name with its hyphen, such as `eawf-`. `env`
/// is the process environment; an empty variable counts as unset.
#[must_use]
pub fn select(flag: Option<&str>, program: Option<&str>, prefix: &str, env: &Env) -> Selection {
    let named = flag
        .map(str::to_owned)
        .or_else(|| {
            env.get("EAWF_INSTANCE")
                .map(|name| name.to_string_lossy().into_owned())
        })
        .or_else(|| {
            program
                .and_then(|stem| stem.strip_prefix(prefix))
                .map(str::to_owned)
        });
    match (named, env.get("EAWF_HOME")) {
        (Some(name), _) => Selection::Named(name),
        (None, Some(home)) => Selection::Home(PathBuf::from(home)),
        (None, None) => Selection::Compiled,
    }
}

impl Selection {
    /// Returns the selected instance name, not yet checked as one.
    ///
    /// `recorded` returns the `instance` of the install record in a hub
    /// home, or `None` when the home has no readable record naming one.
    #[must_use]
    pub fn name(self, recorded: impl FnOnce(&Path) -> Option<String>) -> String {
        match self {
            Self::Named(name) => name,
            Self::Home(home) => recorded(&home).unwrap_or_else(|| TEST_INSTANCE.to_owned()),
            Self::Compiled => BUILD_INSTANCE.to_owned(),
        }
    }
}

/// Reads the bytes of the `owner.json` of `repo` without creating any
/// folder; `None` when the repository has no such file.
///
/// # Errors
///
/// Returns the [`io::Error`] of a file that exists but cannot be read.
pub fn read_owner(repo: &Repo) -> io::Result<Option<Vec<u8>>> {
    // A client never creates the runtime folder: only the owner's hub
    // writes there.
    if !repo.main_root.join(Repo::RUNTIME_DIR_REL).is_dir() {
        return Ok(None);
    }
    match fs::read(repo.runtime_file(RuntimeFile::Owner)?) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// What a repository's `owner.json` holds, as the caller parsed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Owner {
    /// No `owner.json`.
    Unclaimed,
    /// A record that passes its closed parse.
    Claimed {
        /// The owning instance, as written.
        instance: String,
        /// The owner's hub home, where its install record lies.
        hub_home: PathBuf,
    },
    /// A record that fails its closed parse; the parser's message.
    Unreadable(String),
}

/// What the owner's install record names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// The folder holding the owner's binaries.
    pub bin_dir: PathBuf,
    /// The owner's installed version.
    pub version: String,
}

/// Where a client's call runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// In this process: no owner, the owner is the client's instance, or
    /// the process is routed already.
    Here,
    /// In the owner's binary.
    Owner(Hop),
    /// Nowhere: the owner's instance is not installed or its binary is
    /// missing; the owner's name as written.
    Missing(String),
    /// Nowhere: `owner.json` fails its closed parse; the reason.
    Unreadable(String),
}

/// The hand-over of a call to the owner's binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hop {
    /// The owning instance.
    pub owner: Instance,
    /// The owner's binary of the client's kind.
    pub binary: PathBuf,
    /// The owner's installed version.
    pub version: String,
}

/// Decides where the call of a `client` instance runs in a repository
/// whose `owner.json` holds `owner`.
///
/// `env` is the process environment, read for [`ROUTED_VAR`] only.
/// `program` is the client binary's name without extension, such as
/// `eawf` or `eawf-hook`; the owner's binary of that name in its
/// `bin_dir` takes the call. `installed` reads the install record in the
/// owner's hub home, `None` when there is none or it cannot be read.
#[must_use]
pub fn route(
    client: &Instance,
    env: &Env,
    owner: Owner,
    program: &str,
    installed: impl FnOnce(&Path) -> Option<Installed>,
) -> Route {
    if env.get(ROUTED_VAR).is_some() {
        return Route::Here;
    }
    let (name, hub_home) = match owner {
        Owner::Unclaimed => return Route::Here,
        Owner::Unreadable(reason) => return Route::Unreadable(reason),
        Owner::Claimed { instance, .. } if instance == client.as_str() => return Route::Here,
        Owner::Claimed { instance, hub_home } => (instance, hub_home),
    };
    let owner = match Instance::parse(&name) {
        Ok(owner) => owner,
        Err(error) => return Route::Unreadable(format!("instance {name:?}: {error}")),
    };
    let binary_name = format!("{program}{}", std::env::consts::EXE_SUFFIX);
    match installed(&hub_home) {
        Some(record) if record.bin_dir.join(&binary_name).is_file() => Route::Owner(Hop {
            owner,
            binary: record.bin_dir.join(binary_name),
            version: record.version,
        }),
        Some(_) | None => Route::Missing(name),
    }
}

impl Hop {
    /// Returns the command that runs the owner's binary: `--instance
    /// <owner>` before `args`, [`ROUTED_VAR`] set to `client`, and
    /// `EAWF_INSTANCE` set to the owner, so code in the routed process that
    /// selects from the environment alone reaches the owner too.
    ///
    /// `args` are the client's arguments without the program name and
    /// without any `--instance` of its own.
    #[must_use]
    pub fn command<I, A>(&self, client: &Instance, args: I) -> Command
    where
        I: IntoIterator<Item = A>,
        A: AsRef<OsStr>,
    {
        let mut command = crate::process::command(&self.binary);
        command
            .arg("--instance")
            .arg(self.owner.as_str())
            .args(args)
            .env(ROUTED_VAR, client.as_str())
            .env("EAWF_INSTANCE", self.owner.as_str());
        command
    }
}
