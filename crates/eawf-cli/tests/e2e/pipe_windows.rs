//! The named-pipe client on Windows against real hubs: each instance's
//! hub on its own pipe with each client reaching its own, a routed call's
//! exit status coming back across the hop, and `eawf status` answered over
//! the pipe. Every hub runs a throwaway `test-<8 hex>` instance whose
//! roots lie in a temporary `LOCALAPPDATA` and `APPDATA`, because a test
//! home set through `EAWF_HOME` gives a socket endpoint, not a pipe.
#![cfg(windows)]

use std::collections::hash_map::RandomState;
use std::error::Error;
use std::fs;
use std::hash::{BuildHasher as _, Hasher as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use eawf_layout::{Endpoint, Env, GITIGNORE_BLOCK, Instance, Repo, System, User, UserRoots};
use serde_json::{Value, json};
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn Error>>;

/// The command line under test.
const EAWF: &str = env!("CARGO_BIN_EXE_eawf");

/// How long a started hub may take to answer `hub ping`.
const READY_WAIT: Duration = Duration::from_secs(30);

/// A temporary `LOCALAPPDATA` and `APPDATA`, the per-user roots of every
/// instance a test runs, and a folder for repositories.
pub(crate) struct Fixture {
    dir: TempDir,
}

impl Fixture {
    pub(crate) fn new() -> TestResult<Self> {
        let dir = tempfile::Builder::new().prefix("eawf-pipe-").tempdir()?;
        for folder in ["local", "roaming", "repos"] {
            fs::create_dir(dir.path().join(folder))?;
        }
        Ok(Self { dir })
    }

    /// The roots of `instance` that `eawf` and `eawfd` resolve in this
    /// fixture: the hub home, its `hub.json` and the pipe.
    pub(crate) fn roots(&self, instance: &str) -> TestResult<UserRoots> {
        let local = self.dir.path().join("local");
        let roaming = self.dir.path().join("roaming");
        let user = User {
            system: System::host(),
            env: Env::from_iter([
                ("LOCALAPPDATA", local.as_os_str()),
                ("APPDATA", roaming.as_os_str()),
            ]),
            home: self.dir.path().to_path_buf(),
        };
        Ok(user.roots(&Instance::parse(instance)?))
    }

    /// The full name of the pipe of `instance` for the current user.
    pub(crate) fn pipe_name(&self, instance: &str) -> TestResult<String> {
        match self.roots(instance)?.endpoint {
            Endpoint::Pipe(pipe) => Ok(pipe.name(&eawf_platform::sid::current_user_sid()?)),
            Endpoint::Socket(path) => Err(format!("a socket endpoint: {}", path.display()).into()),
        }
    }

    /// Writes the install record of `instance`, naming the folder of the
    /// `eawf` under test as its `bin_dir`, so a routed call runs it.
    fn install(&self, instance: &str) -> TestResult {
        let bin_dir = Path::new(EAWF).parent().ok_or("eawf has no folder")?;
        let hub_home = self.roots(instance)?.hub_home;
        fs::create_dir_all(&hub_home)?;
        let record = json!({
            "instance": instance,
            "version": env!("CARGO_PKG_VERSION"),
            "bin_dir": bin_dir,
            "store_format": { "read_min": 2, "write": 2 },
            "protocol": 1,
            "installed_at": "2026-01-01T00:00:00Z",
        });
        fs::write(hub_home.join("instance.json"), record.to_string())?;
        Ok(())
    }

    /// Puts the fixture's roots into `command` and takes out every
    /// variable that would select another home, instance or repository.
    fn isolate(&self, command: &mut Command) {
        eawf_testkit::without_logins(command, &self.dir.path().join("operator"))
            .env("LOCALAPPDATA", self.dir.path().join("local"))
            .env("APPDATA", self.dir.path().join("roaming"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env_remove("EAWF_HOME")
            .env_remove("EAWF_INSTANCE")
            .env_remove("EAWF_ROOT")
            .env_remove("EAWF_ROUTED")
            .stdin(Stdio::null());
    }

    /// Runs `eawf --instance <instance> <args>` in `cwd`.
    pub(crate) fn eawf(&self, cwd: &Path, instance: &str, args: &[&str]) -> TestResult<Output> {
        let mut command = eawf_layout::process::command(EAWF);
        self.isolate(&mut command);
        Ok(command
            .args(["--instance", instance])
            .args(args)
            .current_dir(cwd)
            .output()?)
    }

    /// Installs `instance`, starts its hub in the foreground and waits
    /// until `eawf hub ping` answers.
    fn start(&self, instance: &str) -> TestResult<Hub> {
        self.install(instance)?;
        let mut command = eawf_layout::process::command(eawf_testkit::binary::eawfd()?);
        self.isolate(&mut command);
        let child = command
            .args(["--instance", instance, "hub", "run", "--foreground"])
            .current_dir(self.dir.path())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()?;
        let mut hub = Hub { child };
        let deadline = Instant::now() + READY_WAIT;
        loop {
            if let Some(status) = hub.child.try_wait()? {
                return Err(format!("the {instance} hub exited with {status}").into());
            }
            let ping = self.eawf(self.dir.path(), instance, &["hub", "ping", "--json"])?;
            if ping.status.success() {
                return Ok(hub);
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "the {instance} hub did not answer ping: {}",
                    describe(&ping)
                )
                .into());
            }
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// A committed managed repository of project `code` with a clean
    /// working tree.
    pub(crate) fn managed(&self, code: &str) -> TestResult<PathBuf> {
        let dir = self.dir.path().join("repos").join(code.to_lowercase());
        fs::create_dir(&dir)?;
        git(&dir, &["init", "--quiet", "--initial-branch=main"])?;
        git(&dir, &["config", "user.name", "eawf fixture"])?;
        git(&dir, &["config", "user.email", ""])?;
        // Kept as created: canonicalizing on Windows gives a `\\?\` path,
        // which git never reports for the repository's root.
        let repo = Repo {
            main_root: dir.clone(),
            class: eawf_layout::Class::Managed,
        };
        if let Some(folder) = repo.decisions().parent() {
            fs::create_dir_all(folder)?;
        }
        fs::write(repo.decisions(), "")?;
        fs::write(
            repo.config(),
            format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{code}\"\n"),
        )?;
        fs::write(dir.join(".gitignore"), GITIGNORE_BLOCK)?;
        git(&dir, &["add", "--all"])?;
        git(&dir, &["commit", "--quiet", "-m", "chore: fixture"])?;
        Ok(dir)
    }

    /// Registers the repository at `dir` with the hub of `owner`, which
    /// claims it.
    fn add(&self, dir: &Path, owner: &str) -> TestResult {
        let added = self.eawf(dir, owner, &["repo", "add", "."])?;
        if added.status.success() {
            Ok(())
        } else {
            Err(format!("repo add as {owner}: {}", describe(&added)).into())
        }
    }
}

/// A hub process, killed on drop.
struct Hub {
    child: Child,
}

impl Hub {
    fn pid(&self) -> u64 {
        u64::from(self.child.id())
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        // The hub may have exited already; either way it is gone once wait
        // returns.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Returns a fresh throwaway instance name, `test-<8 hex>`; the standard
/// library seeds each `RandomState` afresh.
pub(crate) fn test_instance() -> String {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    format!("test-{:08x}", hasher.finish() >> 32)
}

/// Whether a pipe named `name` exists: waiting for it succeeds, or fails
/// only because every instance is busy or the short wait ran out.
pub(crate) fn pipe_exists(name: &str) -> bool {
    match eawf_platform::pipe::wait(name, Duration::from_millis(1)) {
        Ok(()) => true,
        Err(error) => error.kind() != std::io::ErrorKind::NotFound,
    }
}

fn git(dir: &Path, args: &[&str]) -> TestResult {
    let output = eawf_layout::process::command("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!("git {} failed: {}", args.join(" "), describe(&output)).into())
    }
}

pub(crate) fn describe(output: &Output) -> String {
    format!(
        "exit {:?}\nstdout: {}\nstderr: {}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The JSON document a `--json` run printed on stdout.
pub(crate) fn document(output: &Output) -> TestResult<Value> {
    serde_json::from_slice(&output.stdout)
        .map_err(|error| format!("stdout is not JSON ({error}): {}", describe(output)).into())
}

/// The pid of the hub whose status a `--json` run printed.
fn answered_by(output: &Output) -> TestResult<Option<u64>> {
    Ok(document(output)?["result"]["pid"].as_u64())
}

#[test]
fn pipe_instances_each_client_reaches_its_own_hub_on_its_own_pipe() -> TestResult {
    let fixture = Fixture::new()?;
    let instances = [test_instance(), test_instance()];
    assert_ne!(instances[0], instances[1]);
    let hubs = [fixture.start(&instances[0])?, fixture.start(&instances[1])?];

    let pipes = [
        fixture.pipe_name(&instances[0])?,
        fixture.pipe_name(&instances[1])?,
    ];
    assert_ne!(pipes[0], pipes[1]);
    for (instance, (hub, pipe)) in instances.iter().zip(hubs.iter().zip(&pipes)) {
        assert!(pipe_exists(pipe), "no pipe {pipe}");
        let status = fixture.eawf(fixture.dir.path(), instance, &["hub", "status", "--json"])?;
        assert_eq!(status.status.code(), Some(0), "{}", describe(&status));
        assert_eq!(answered_by(&status)?, Some(hub.pid()), "{instance}");
    }
    Ok(())
}

#[test]
fn pipe_routed_exit_code_crosses_the_hop_to_the_owners_hub() -> TestResult {
    let fixture = Fixture::new()?;
    let (client, owner) = (test_instance(), test_instance());
    let _client_hub = fixture.start(&client)?;
    let owner_hub = fixture.start(&owner)?;
    let def = fixture.managed("DEF")?;
    fixture.add(&def, &owner)?;

    let started = Instant::now();
    let direct = fixture.eawf(&def, &owner, &["status", "--json"])?;
    let direct_time = started.elapsed();
    let started = Instant::now();
    let routed = fixture.eawf(&def, &client, &["status", "--json"])?;
    let routed_time = started.elapsed();

    assert_eq!(direct.status.code(), Some(0), "{}", describe(&direct));
    assert_eq!(routed.status.code(), Some(0), "{}", describe(&routed));
    assert_eq!(answered_by(&routed)?, Some(owner_hub.pid()));
    assert_eq!(
        String::from_utf8_lossy(&routed.stderr),
        format!(
            "eawf: DEF is owned by instance {owner}; using its eawf {}\n",
            env!("CARGO_PKG_VERSION")
        )
    );
    println!(
        "routing hop: direct {} ms, routed {} ms, added {} ms",
        direct_time.as_millis(),
        routed_time.as_millis(),
        routed_time.saturating_sub(direct_time).as_millis()
    );

    let refused_direct =
        fixture.eawf(&def, &owner, &["milestone", "show", "MLS-0999", "--json"])?;
    let refused = fixture.eawf(&def, &client, &["milestone", "show", "MLS-0999", "--json"])?;
    assert_eq!(
        refused_direct.status.code(),
        Some(1),
        "{}",
        describe(&refused_direct)
    );
    assert_eq!(refused.status.code(), Some(1), "{}", describe(&refused));
    assert_eq!(
        document(&refused)?["errors"][0]["code"],
        "identity_not_found",
        "the owner's refusal comes back through the routed child"
    );
    Ok(())
}

#[test]
fn pipe_status_reaches_the_running_hub_over_the_pipe() -> TestResult {
    let fixture = Fixture::new()?;
    let instance = test_instance();
    let hub = fixture.start(&instance)?;
    let abc = fixture.managed("ABC")?;
    fixture.add(&abc, &instance)?;

    let status = fixture.eawf(&abc, &instance, &["status", "--json"])?;

    assert_eq!(status.status.code(), Some(0), "{}", describe(&status));
    assert_eq!(answered_by(&status)?, Some(hub.pid()));
    assert_eq!(String::from_utf8_lossy(&status.stderr), "");
    Ok(())
}
