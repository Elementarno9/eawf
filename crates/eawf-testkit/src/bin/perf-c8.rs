//! The probe of perf check 8: instance isolation between a `default` and a
//! `dev` hub running together.
//!
//! Usage: `perf-c8 --json`, as `cargo xtask perf` runs it, with
//! `EAWF_PERF_BIN_DIR` naming the folder that holds `eawfd` and `eawf`. It
//! prints exactly one JSON row; the exit status is that of
//! [`eawf_testkit::perf::main`].
//!
//! Both instances live in a temporary home whose four per-instance user
//! roots are set, each installed with a binary folder holding the `eawf`
//! of the bin folder, and each owning one repository. Isolation holds when
//! every repository answers `eawf status` from its owner whichever
//! instance asks, a non-owner mutation with routing forced off exits 3
//! `repo_owned_by_instance`, both hubs still run at the end, and a planted
//! 0.7.4 home folder is byte-identical before and after.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    eawf_testkit::perf::main(probe::CHECK, probe::THRESHOLD, probe::measure)
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("perf-c8: the hub probes measure on Linux only");
    std::process::ExitCode::from(2)
}

#[cfg(target_os = "linux")]
mod probe {
    use std::fs;
    use std::io;
    use std::os::unix::fs::PermissionsExt as _;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, Output, Stdio};
    use std::thread;
    use std::time::{Duration, Instant};

    use eawf_layout::{Class, Repo, process};
    use eawf_model::repo_ops::RepoAddParams;
    use eawf_testkit::Client;
    use eawf_testkit::perf::Row;
    use eawf_testkit::shipped::shipped;
    use serde_json::{Value, json};

    /// The check number.
    pub const CHECK: u8 = 8;

    /// The pinned threshold.
    pub const THRESHOLD: &str = "instance isolation holds";

    /// The two instances, both throwaway instances under the temporary
    /// home.
    const INSTANCES: [&str; 2] = ["default", "dev"];

    /// The non-owner mutation: create one Track.
    const CREATE_TRACK: [&str; 8] = [
        "--json",
        "track",
        "create",
        "TRK-ISO",
        "--name",
        "isolation",
        "--actor",
        "operator:OP-0001",
    ];

    /// The exit status and error code of a mutation in a repository
    /// another instance owns.
    const EXIT_OWNED: i32 = 3;
    const OWNED: &str = "repo_owned_by_instance";

    /// The folder the temporary home is made in, short enough for the
    /// socket paths below it.
    const SHORT_ROOT: &str = "/tmp";

    /// How long a hub may take to answer ping ready.
    const READY_WAIT: Duration = Duration::from_secs(10);

    /// The pause between two pings of a starting hub.
    const READY_POLL: Duration = Duration::from_millis(10);

    /// The home folder an eawf 0.7.4 install kept, planted in the
    /// temporary home.
    const LEGACY_HOME: &str = ".eawf";

    /// One isolation check and whether it held.
    struct Held {
        what: String,
        held: bool,
    }

    /// Starts both hubs, gives each one repository, runs the isolation
    /// checks through the `eawf` of the bin folder and judges them.
    ///
    /// # Errors
    ///
    /// Returns the error of a fixture step, a hub that cannot be started
    /// or misses its ready wait, a refused `repo.add` and an `eawf` that
    /// cannot be started.
    pub fn measure() -> io::Result<Row> {
        let eawf = shipped("eawf")?;
        let eawfd = shipped("eawfd")?;
        let scratch = tempfile::Builder::new()
            .prefix("eawf-perf-c8-")
            .tempdir_in(SHORT_ROOT)?;
        let mut homes = Homes {
            root: fs::canonicalize(scratch.path())?,
            eawf,
            hubs: Vec::new(),
        };
        homes.prepare()?;
        let before = homes.legacy_snapshot()?;
        for instance in INSTANCES {
            homes.start(instance, &eawfd)?;
        }
        let abc = homes.repo("abc", "ABC", "default")?;
        let def = homes.repo("def", "DEF", "dev")?;

        let mut checks = Vec::new();
        for (dir, code, owner) in [(&abc, "ABC", "default"), (&def, "DEF", "dev")] {
            let owner_pid = homes.pid(owner);
            for client in INSTANCES {
                let output = homes.eawf(dir, client, &["status", "--json"]).output()?;
                checks.push(Held {
                    what: format!("status of {code} from {client} answered by {owner}"),
                    held: output.status.success() && answered_by(&output) == owner_pid,
                });
            }
        }
        let forced = homes
            .eawf(&abc, "dev", &CREATE_TRACK)
            .env("EAWF_ROUTED", "default")
            .output()?;
        checks.push(Held {
            what: format!(
                "a dev mutation in ABC with routing forced off exits {EXIT_OWNED} {OWNED}"
            ),
            held: forced.status.code() == Some(EXIT_OWNED) && error_code(&forced) == OWNED,
        });
        checks.push(Held {
            what: "both hubs still run".to_owned(),
            held: homes.all_running()?,
        });
        checks.push(Held {
            what: "the 0.7.4 home folder is byte-identical".to_owned(),
            held: homes.legacy_snapshot()? == before,
        });
        Ok(row(&checks))
    }

    /// The temporary home with its user roots, and the hubs running in it,
    /// killed on drop.
    struct Homes {
        root: PathBuf,
        eawf: PathBuf,
        hubs: Vec<(&'static str, Child)>,
    }

    impl Homes {
        fn path(&self, name: &str) -> PathBuf {
            self.root.join(name)
        }

        fn hub_home(&self, instance: &str) -> PathBuf {
            self.path("state").join("eawf").join(instance)
        }

        fn socket(&self, instance: &str) -> PathBuf {
            self.path("run")
                .join("eawf")
                .join(instance)
                .join("hub.sock")
        }

        fn pid(&self, instance: &str) -> Option<u64> {
            self.hubs
                .iter()
                .find(|(name, _)| *name == instance)
                .map(|(_, child)| u64::from(child.id()))
        }

        /// Creates the home and the four user roots, and plants the 0.7.4
        /// home folder.
        fn prepare(&self) -> io::Result<()> {
            for folder in ["home", "config", "state", "cache", "run"] {
                fs::create_dir(self.path(folder))?;
            }
            fs::set_permissions(self.path("run"), fs::Permissions::from_mode(0o700))?;
            let legacy = self.path("home").join(LEGACY_HOME);
            fs::create_dir_all(legacy.join("instances"))?;
            fs::write(legacy.join("config.yaml"), "hub: legacy\n")?;
            fs::write(legacy.join("instances").join("x.json"), "{\"x\": 1}\n")?;
            Ok(())
        }

        /// A cleared environment holding `PATH`, the home, the four user
        /// roots and git switched off from the user's configuration.
        fn roots(&self, command: &mut Command) {
            command
                .env_clear()
                .env("PATH", std::env::var_os("PATH").unwrap_or_default())
                .env("HOME", self.path("home"))
                .env("XDG_CONFIG_HOME", self.path("config"))
                .env("XDG_STATE_HOME", self.path("state"))
                .env("XDG_CACHE_HOME", self.path("cache"))
                .env("XDG_RUNTIME_DIR", self.path("run"))
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1");
        }

        /// Installs `instance` with a binary folder holding the `eawf`
        /// under test, starts its hub and waits until it answers ready.
        fn start(&mut self, instance: &'static str, eawfd: &Path) -> io::Result<()> {
            let bin = self.path(&format!("bin-{instance}"));
            fs::create_dir(&bin)?;
            std::os::unix::fs::symlink(&self.eawf, bin.join("eawf"))?;
            let hub_home = self.hub_home(instance);
            fs::create_dir_all(&hub_home)?;
            let record = json!({
                "instance": instance,
                "version": env!("CARGO_PKG_VERSION"),
                "bin_dir": bin,
                "store_format": { "read_min": 2, "write": 2 },
                "protocol": 1,
                "installed_at": "2026-01-01T00:00:00Z",
            });
            fs::write(hub_home.join("instance.json"), record.to_string())?;
            let mut command = process::command(eawfd);
            self.roots(&mut command);
            let child = command
                .args(["--instance", instance, "hub", "run", "--foreground"])
                .current_dir(self.path("home"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()?;
            self.hubs.push((instance, child));
            let deadline = Instant::now() + READY_WAIT;
            while Instant::now() < deadline {
                if let Ok(mut client) = Client::connect(&self.socket(instance))
                    && let Ok(answer) = client.call("daemon.ping", &json!({}))
                    && answer["result"]["state"] == "ready"
                {
                    return Ok(());
                }
                thread::sleep(READY_POLL);
            }
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the {instance} hub did not answer ready"),
            ))
        }

        /// A managed git repository `name` of project `code`, added to the
        /// registry of `owner`, which claims it.
        fn repo(&self, name: &str, code: &str, owner: &str) -> io::Result<PathBuf> {
            let dir = self.path(name);
            fs::create_dir(&dir)?;
            let mut git = process::command("git");
            self.roots(&mut git);
            let status = git
                .args(["init", "--quiet"])
                .current_dir(&dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .status()?;
            if !status.success() {
                return Err(io::Error::other(format!("git init exited with {status}")));
            }
            let repo = Repo {
                main_root: dir.clone(),
                class: Class::Managed,
            };
            if let Some(folder) = repo.decisions().parent() {
                fs::create_dir_all(folder)?;
            }
            fs::write(repo.decisions(), "")?;
            fs::write(
                repo.config(),
                format!("schema_version = \"2.0\"\n\n[project]\ncode = \"{code}\"\n"),
            )?;
            let params = RepoAddParams {
                idempotency_key: format!("perf-c8-add-{code}"),
                path: dir.clone(),
                workspace: None,
            };
            let answer = Client::connect(&self.socket(owner))?
                .call("repo.add", &serde_json::to_value(&params)?)?;
            if answer.get("result").is_none() {
                return Err(io::Error::other(format!("repo.add {code}: {answer}")));
            }
            Ok(dir)
        }

        /// `eawf <args>` in `cwd` as `instance`.
        fn eawf(&self, cwd: &Path, instance: &str, args: &[&str]) -> Command {
            let mut command = process::command(&self.eawf);
            self.roots(&mut command);
            command
                .env("EAWF_INSTANCE", instance)
                .args(args)
                .current_dir(cwd)
                .stdin(Stdio::null())
                .stderr(Stdio::null());
            command
        }

        /// Whether every started hub is still running.
        fn all_running(&mut self) -> io::Result<bool> {
            for (_, child) in &mut self.hubs {
                if child.try_wait()?.is_some() {
                    return Ok(false);
                }
            }
            Ok(self.hubs.len() == INSTANCES.len())
        }

        /// Every file below the planted 0.7.4 home folder with its bytes.
        fn legacy_snapshot(&self) -> io::Result<Vec<(PathBuf, Vec<u8>)>> {
            let mut files = Vec::new();
            let mut pending = vec![self.path("home").join(LEGACY_HOME)];
            while let Some(dir) = pending.pop() {
                for entry in fs::read_dir(dir)? {
                    let entry = entry?;
                    let path = entry.path();
                    if entry.file_type()?.is_dir() {
                        pending.push(path);
                    } else {
                        let bytes = fs::read(&path)?;
                        files.push((path, bytes));
                    }
                }
            }
            files.sort();
            Ok(files)
        }
    }

    impl Drop for Homes {
        fn drop(&mut self) {
            for (_, child) in &mut self.hubs {
                // The hub may have exited already; either way it is gone
                // once wait returns.
                let _ = child.kill();
                let _ = child.wait();
            }
        }
    }

    /// The JSON document a `--json` run printed; `Null` when it printed
    /// none.
    fn document(output: &Output) -> Value {
        serde_json::from_slice(&output.stdout).unwrap_or(Value::Null)
    }

    /// The pid of the hub whose `daemon.status` answer a run printed.
    fn answered_by(output: &Output) -> Option<u64> {
        document(output)["result"]["pid"].as_u64()
    }

    /// The code of the first error a refused run printed; empty when none.
    fn error_code(output: &Output) -> String {
        document(output)["errors"][0]["code"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    /// Judges `checks`: isolation holds when every check held.
    fn row(checks: &[Held]) -> Row {
        let held = checks.iter().filter(|check| check.held).count();
        let broken: Vec<&str> = checks
            .iter()
            .filter(|check| !check.held)
            .map(|check| check.what.as_str())
            .collect();
        let mut measured = format!("{held} of {} isolation checks held", checks.len());
        if !broken.is_empty() {
            measured.push_str("; broken: ");
            measured.push_str(&broken.join("; "));
        }
        Row {
            check: CHECK,
            threshold: THRESHOLD,
            measured,
            pass: !checks.is_empty() && broken.is_empty(),
        }
    }
}
