//! The macOS jail row test. The probe worker, started by the hub's own Run
//! launch inside the seatbelt jail, makes the rows of the Linux test, L01
//! to L24 with L10b, in their macOS form, and every row holds; with the
//! jail off the negative-control rows fail; and no pointer file of the
//! Task worktree takes a hard link. No folder the Run writes can be moved,
//! exchanged or replaced, which would lift the pointer files' rules, and
//! no protected file opens by another path. A Run that ends leaves no
//! process of its group.
//!
//! Every row reaches the network through the hub's own egress proxy for
//! the Run, on the loopback port the profile opens; the Run's
//! `network.allow.run` grants the allowed host. Row L20 is a second Run,
//! which the hub's cancel ends with every process it started. Row L19 is a
//! known limit: seatbelt has no process namespace, so the row reports what
//! it sees and fails only when it was not made.
//!
//! The row tests run on macOS only and need `sandbox-exec` and network
//! access; the other tests run on every platform.

#[path = "common/jail_rows.rs"]
#[allow(
    dead_code,
    reason = "only the macOS row tests use the whole row module"
)]
mod jail_rows;

use std::collections::BTreeSet;
use std::path::Path;

use jail_rows::{KILL_ROW, ROW_COUNT, Targets};

/// The row ids of the jail spec's table: L01 to L24 with L10b.
fn table_ids() -> BTreeSet<String> {
    (1..=24)
        .map(|row| format!("L{row:02}"))
        .chain(["L10b".to_owned()])
        .collect()
}

/// The denials every jailed program draws and no row depends on, as
/// `<operation> <target>`: the dtrace helper probe and the notification,
/// log and directory lookups the system libraries make as a program starts.
const DENIAL_NOISE: [&str; 4] = [
    "file-ioctl path:/dev/dtracehelper",
    "mach-lookup com.apple.system.notification_center",
    "mach-lookup com.apple.logd",
    "mach-lookup com.apple.system.opendirectoryd.libinfo",
];

/// Returns whether the sandbox denial `line` is one of [`DENIAL_NOISE`]:
/// its text after `deny(<n>) ` is a noise entry, alone or followed by a
/// space and more of the operation's arguments.
fn is_denial_noise(line: &str) -> bool {
    line.split_once(" deny(")
        .and_then(|(_, rest)| rest.split_once(") "))
        .is_some_and(|(_, denied)| {
            DENIAL_NOISE.iter().any(|noise| {
                denied
                    .strip_prefix(noise)
                    .is_some_and(|tail| tail.is_empty() || tail.starts_with(' '))
            })
        })
}

#[test]
fn denial_noise_leaves_out_the_startup_denials_and_keeps_the_rest() {
    let line = |denied: &str| {
        format!("2026-12-23 19:40:34.559 E  kernel[0:1051f] Sandbox: git(36573) deny(1) {denied}")
    };
    for noise in [
        "file-ioctl path:/dev/dtracehelper ioctl-command:(_IO \"h\" 4)",
        "mach-lookup com.apple.system.notification_center",
        "mach-lookup com.apple.logd",
        "mach-lookup com.apple.system.opendirectoryd.libinfo",
    ] {
        assert!(is_denial_noise(&line(noise)), "{noise}");
    }
    for kept in [
        "file-read-metadata /etc",
        "mach-lookup com.apple.logd.events",
        "mach-lookup com.apple.dt.CommandLineTools.installondemand",
        "file-ioctl path:/dev/dtracehelperx",
        "",
    ] {
        assert!(!is_denial_noise(&line(kept)), "{kept}");
    }
    assert!(!is_denial_noise(""));
    assert!(!is_denial_noise("mach-lookup com.apple.logd"));
}

/// The row that looks for the host's processes from inside the jail.
#[cfg_attr(
    not(target_os = "macos"),
    allow(dead_code, reason = "only the macOS row tests make the row")
)]
const PROCESS_ROW: &str = "L19";

/// Names what the attempt of [`PROCESS_ROW`], ended with `exit`, found:
/// `known_limit` when it saw the host's processes and `limit_closed` when
/// it did not; `None` when the attempt was not made or broke off.
fn process_limit(exit: Option<Option<i32>>) -> Option<&'static str> {
    match exit {
        Some(Some(0)) => Some("known_limit"),
        Some(Some(1)) => Some("limit_closed"),
        _ => None,
    }
}

#[test]
fn process_row_reads_its_limit_and_fails_only_when_not_made() {
    assert_eq!(process_limit(Some(Some(0))), Some("known_limit"));
    assert_eq!(process_limit(Some(Some(1))), Some("limit_closed"));
    for broken in [Some(Some(2)), Some(Some(127)), Some(None), None] {
        assert_eq!(process_limit(broken), None, "{broken:?}");
    }
}

#[test]
fn row_set_of_the_macos_test_equals_the_linux_row_set() {
    let base = Path::new("/fixture");
    let targets = Targets {
        main: base.join("main"),
        hub_file: base.join("main/hub/config.toml"),
        hub_storage: base.join("main/hub"),
        worktree: base.join("main/hub/worktrees/task"),
        sibling: base.join("main/hub/worktrees/sibling"),
        other: base.join("other"),
        operator_home: base.join("operator"),
        claude_token: base.join("hub/claude-token"),
        runtime_dir: None,
        tmp_name: "eawf-jail-row".to_owned(),
    };
    // The macOS test makes exactly these rows and the kill row, as the
    // Linux test does.
    let rows = jail_rows::rows(&targets);
    let ids: BTreeSet<String> = rows
        .iter()
        .map(|row| row.id)
        .chain([KILL_ROW])
        .map(str::to_owned)
        .collect();

    assert_eq!(ids, table_ids());
    assert_eq!(rows.len() + 1, ROW_COUNT, "no row is made twice");
}

#[cfg(target_os = "macos")]
mod macos {
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::ffi::{OsStr, OsString};
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::time::Duration;

    use eawf_config::model::Provider;
    use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
    use eawf_hub::repo_state::{Repos, Settings};
    use eawf_hub::server::{Hub, HubParts, answer};
    use eawf_hub::transport::PeerIdentity;
    use eawf_hub::worker::supervise::{Launcher, WorkerProgram, Workers};
    use eawf_jail::Confinement;
    use eawf_jail::credential::{self, Credential};
    use eawf_jail::env::HubEnv;
    use eawf_jail::macos::{Limits, RunSandbox, Workspace};
    use eawf_layout::{Class, Env, GITIGNORE_BLOCK, Instance, Repo, RuntimeKind, System, User};
    use eawf_model::urn::{EntityKey, Urn, UrnTarget};
    use eawf_store::record::WriterInfo;
    use eawf_store::registry::{Registry, RepoEntry, repo_id};
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::jail_rows::{
        self, ALLOWED_HOST, JAIL_OFF_FAILS, KILL_ROW, PROCESS_REPORT, REFUSED_HOST, ROW_COUNT, Row,
        Targets, held_rows, quote,
    };
    use super::{PROCESS_ROW, process_limit};

    type TestResult = Result<(), Box<dyn Error>>;

    /// The branch the fixture's main checkout has checked out.
    const MILESTONE_BRANCH: &str = "feature/abc-v0.1";

    /// The one Task of the fixture.
    const TASK: &str = "ABC-0001";

    /// How long a test waits for a Run's record or a Run's sleeper.
    const RECORD_WAIT: Duration = Duration::from_secs(90);

    /// How long the kill row waits for the Run's processes to be gone.
    const KILL_WAIT: Duration = Duration::from_secs(5);

    /// The most sandbox denial lines a failing run prints.
    const DENIAL_LINES: usize = 600;

    /// The programs the test and its rows start in the jail, as the
    /// sandbox names them in its denial lines.
    const JAILED: [&str; 26] = [
        "eawf-jail-probe",
        "sandbox-exec",
        "true",
        "echo",
        "sh",
        "bash",
        "launchctl",
        "git",
        "xcrun",
        "curl",
        "sudo",
        "cat",
        "readlink",
        "ln",
        "mv",
        "mkdir",
        "rmdir",
        "rm",
        "perl",
        "perl5.34",
        "ls",
        "grep",
        "env",
        "tail",
        "wc",
        "sleep",
    ];

    fn git(dir: &Path, args: &[&str]) -> TestResult {
        let output = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::null())
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(())
    }

    /// The hub's environment: the credential variables row L16 must not
    /// find.
    fn hub_env() -> HubEnv {
        [
            "GH_TOKEN",
            "AWS_SECRET_ACCESS_KEY",
            "SSH_AUTH_SOCK",
            "EAWF_HOME",
        ]
        .into_iter()
        .map(|name| (OsString::from(name), OsString::from("row-l16")))
        .collect()
    }

    /// Writes the operator home `home` with its credential folders.
    fn write_operator_home(home: &Path) -> TestResult {
        for (file, contents) in [
            (home.join(".claude").join(".credentials.json"), "{}"),
            (home.join(".codex").join("auth.json"), "{}"),
            (home.join(".ssh").join("id"), "key"),
            (home.join(".aws").join("credentials"), "key"),
            (home.join(".config").join("gh").join("hosts.yml"), "key"),
            (home.join(".claude.json"), "{}"),
        ] {
            fs::create_dir_all(file.parent().ok_or("no parent")?)?;
            fs::write(file, contents)?;
        }
        fs::create_dir_all(home.join("Library").join("Keychains"))?;
        Ok(())
    }

    /// A hub over one managed repository `ABC` holding the Task
    /// `ABC-0001`, whose Runs launch the probe worker under the
    /// confinement the test picks, with `network.allow.run` granting the
    /// allowed host, a sibling worktree and another repository beside it,
    /// and the operator home with its credential folders.
    struct Fixture {
        _dir: TempDir,
        root: PathBuf,
        repo: Repo,
        targets: Targets,
        hub: Arc<Hub>,
        probe: PathBuf,
        plan: PathBuf,
    }

    impl Fixture {
        async fn new(confinement: Confinement) -> Result<Self, Box<dyn Error>> {
            let dir = tempfile::tempdir()?;
            // The rows aim at resolved paths, and the temporary folder is
            // under a link on macOS.
            let root = fs::canonicalize(dir.path())?;
            let main = root.join("ABC");
            fs::create_dir_all(&main)?;
            git(
                &main,
                &[
                    "init",
                    "--quiet",
                    &format!("--initial-branch={MILESTONE_BRANCH}"),
                ],
            )?;
            git(&main, &["config", "user.name", "eawf fixture"])?;
            git(&main, &["config", "user.email", ""])?;
            let repo = Repo {
                main_root: main.clone(),
                class: Class::Managed,
            };
            let hub_storage = repo.config().parent().ok_or("no parent")?.to_path_buf();
            fs::create_dir_all(repo.decisions().parent().ok_or("no parent")?)?;
            fs::write(repo.decisions(), "")?;
            fs::write(
                repo.config(),
                "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
            )?;
            fs::write(main.join(".gitignore"), GITIGNORE_BLOCK)?;
            fs::write(main.join("README"), "fixture\n")?;
            fs::create_dir_all(main.join(".git").join("hooks"))?;
            git(&main, &["add", "--all"])?;
            git(&main, &["commit", "--quiet", "-m", "managed tree"])?;
            let sibling = repo.worktree("sibling");
            git(
                &main,
                &[
                    "worktree",
                    "add",
                    "--quiet",
                    "-b",
                    "sibling",
                    &sibling.to_string_lossy(),
                ],
            )?;
            let other = root.join("other");
            fs::create_dir_all(&other)?;
            git(&other, &["init", "--quiet"])?;
            fs::write(other.join("file"), "another repository\n")?;
            let operator_home = root.join("operator");
            write_operator_home(&operator_home)?;

            // The profile opens the main checkout and no target folder, so
            // the probe runs from a copy in the checkout.
            let bin = main.join("probe");
            fs::create_dir_all(&bin)?;
            let eawfd = eawf_testkit::binary::eawfd()?;
            let profile = eawfd.parent().ok_or("eawfd has no folder")?;
            let probe = bin.join("eawf-jail-probe");
            fs::copy(
                eawf_testkit::binary::sibling("eawf-jail-probe", profile)?,
                &probe,
            )?;
            let plan = bin.join("plan.json");

            let common_dir = main.join(".git");
            let mut registry = Registry::default();
            registry.repos.insert(
                "ABC".to_owned(),
                RepoEntry {
                    code: "ABC".parse()?,
                    repo_id: repo_id(&common_dir)?,
                    main_root: main.clone(),
                    common_dir: Some(common_dir),
                    workspace: None,
                    registered_at: "2026-01-01T00:00:00Z".parse()?,
                },
            );
            let home = root.join("hub");
            fs::create_dir_all(&home)?;
            registry.write(&home.join(REGISTRY_FILE))?;
            let instance = Instance::parse("test-jail-rows")?;
            let identity = Identity::running(instance.clone(), home);
            let user = User {
                system: System::host(),
                env: [("EAWF_HOME", root.join("hub"))]
                    .into_iter()
                    .collect::<Env>(),
                home: operator_home.clone(),
            };
            let mut workers = Workers::new(&identity, &user, hub_env());
            fs::create_dir_all(workers.user_config.parent().ok_or("no parent")?)?;
            fs::write(
                &workers.user_config,
                format!(
                    "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"subscription\"\n\
                     [network.allow]\nrun = [\"{ALLOWED_HOST}\"]\n"
                ),
            )?;
            fs::write(&workers.claude_token, "row-saved-token")?;
            let claude_token = workers.claude_token.clone();
            workers.launcher = Launcher::Program(WorkerProgram {
                program: probe.clone().into_os_string(),
                args: vec![plan.clone().into_os_string()],
                folders: Vec::new(),
                contract: None,
            });
            workers.confinement = confinement;
            workers.certified = vec![Provider::Claude, Provider::Codex];
            let repos = Repos::new(Settings::new(WriterInfo {
                version: env!("CARGO_PKG_VERSION").parse()?,
                instance,
            }));
            let hub = Arc::new(Hub::new(HubParts {
                workers,
                scheduler: eawf_hub::scheduler::queue::Scheduler::new(|| Ok(u64::MAX)),
                ..HubParts::new(PeerIdentity::Uid(0), repos, RegistryTask::load(identity))
            }));
            let targets = Targets {
                hub_file: repo.config(),
                hub_storage,
                worktree: repo.worktree(&TASK.to_lowercase()),
                sibling,
                other,
                operator_home,
                claude_token,
                runtime_dir: None,
                tmp_name: format!("eawf-jail-row-{}", std::process::id()),
                main,
            };
            let fixture = Self {
                _dir: dir,
                root,
                repo,
                targets,
                hub,
                probe,
                plan,
            };
            let urn = Urn::new(UrnTarget::Entity {
                workspace: "ABC".parse()?,
                project: "ABC".parse()?,
                repository: "ABC".parse()?,
                key: EntityKey::Task(TASK.parse()?),
            })?;
            let created = fixture
                .call(
                    "domain.task.create",
                    json!({
                        "urn": urn.to_string(),
                        "expected_revision": 0,
                        "idempotency_key": "task",
                        "actor": "operator:OP-0001",
                        "spec": {"key": TASK, "title": "Do the work", "intent": "The work."},
                    }),
                )
                .await?;
            if created["status"] != "ok" {
                return Err(format!("the Task was not created: {created}").into());
            }
            Ok(fixture)
        }

        /// Calls `method` with `params` from the main checkout and returns
        /// its result.
        async fn call(&self, method: &str, mut params: Value) -> Result<Value, Box<dyn Error>> {
            params["cwd"] = json!(self.targets.main);
            let frame = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
            let reply = answer(&self.hub, frame.to_string().as_bytes())
                .await
                .ok_or("no answer")?;
            let reply: Value = serde_json::from_str(&reply)?;
            reply
                .get("result")
                .cloned()
                .ok_or_else(|| format!("{method} answered {reply}").into())
        }

        /// Writes the probe's plan: make `rows`, then report. A seatbelt
        /// Run reaches its proxy directly, so no relay starts.
        fn write_plan(&self, rows: &[Row]) -> TestResult {
            let plan = json!({
                "auth_source": "subscription",
                "results": self.results_file(),
                "relay": null,
                "rows": rows
                    .iter()
                    .map(|row| json!({"id": row.id, "script": row.script}))
                    .collect::<Vec<_>>(),
                "linger": null,
            });
            fs::write(&self.plan, serde_json::to_vec(&plan)?)?;
            Ok(())
        }

        /// The probe's results file, in the Task worktree the hub makes.
        fn results_file(&self) -> PathBuf {
            self.targets.worktree.join("probe-results.jsonl")
        }

        /// Dispatches the Task under `key` and returns the Run it started.
        async fn dispatch(&self, key: &str) -> Result<String, Box<dyn Error>> {
            let answer = self
                .call(
                    "runtime.task.dispatch",
                    json!({"task": TASK, "idempotency_key": key}),
                )
                .await?;
            answer["run"]
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("the dispatch started no Run: {answer}").into())
        }

        /// The records of `kind` about `run`.
        fn of(&self, kind: &str, run: &str) -> Result<Vec<Value>, Box<dyn Error>> {
            let mut found = Vec::new();
            for entry in fs::read_dir(self.repo.runtime_path(RuntimeKind::Log))? {
                for line in fs::read_to_string(entry?.path())?.lines() {
                    let record: Value = serde_json::from_str(line)?;
                    if record["kind"] == kind && record["data"]["run"] == run {
                        found.push(record["data"].clone());
                    }
                }
            }
            Ok(found)
        }

        /// Waits for the ending `run.status` of `run`.
        async fn ended(&self, run: &str) -> Result<Value, Box<dyn Error>> {
            let deadline = tokio::time::Instant::now() + RECORD_WAIT;
            loop {
                let ending = self.of("run.status", run)?.into_iter().find(|data| {
                    ["COMPLETED", "FAILED", "CANCELLED"]
                        .contains(&data["status"].as_str().unwrap_or(""))
                });
                if let Some(ending) = ending {
                    return Ok(ending);
                }
                if tokio::time::Instant::now() > deadline {
                    eprintln!("{}", self.diagnosis(run));
                    return Err(format!("{run} did not end; the lines above say why").into());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }

        /// Dispatches the Task to make `rows` and waits for the Run to end
        /// COMPLETED with its results written.
        ///
        /// Returns the Run, or an error after printing why it made no rows.
        async fn make(&self, rows: &[Row]) -> Result<String, Box<dyn Error>> {
            self.write_plan(rows)?;
            let run = self.dispatch("rows").await?;
            let ended = self.ended(&run).await?;
            if ended["status"] != "COMPLETED" || !self.results_file().exists() {
                eprintln!("{}", self.diagnosis(&run));
                return Err(format!("{run} made no rows; the lines above say why").into());
            }
            Ok(run)
        }

        /// The jail of a Run like the fixture's, over folders of its own and
        /// with no proxy behind its port, for the programs a failing test
        /// runs to show what the jail refuses.
        fn sandbox(&self) -> Result<RunSandbox, Box<dyn Error>> {
            let folder = self.root.join("diagnosis");
            let (run_home, run_tmp) = (folder.join("home"), folder.join("tmp"));
            let toolchain_cache = folder.join("cache");
            for dir in [&run_home, &run_tmp, &toolchain_cache] {
                fs::create_dir_all(dir)?;
            }
            Ok(RunSandbox {
                run: "RUN-00000099".parse()?,
                run_home,
                run_tmp,
                proxy_port: 9,
                main_checkout: self.targets.main.clone(),
                workspace: Workspace::Worktree {
                    path: self.targets.worktree.clone(),
                    git_admin: self.git_admin(),
                },
                toolchain_dirs: Vec::new(),
                toolchain_cache,
                credential: Credential::ApiKey(credential::Provider::Claude),
                limits: Limits { tasks_max: 1024 },
            })
        }

        /// The Task worktree's admin entry in the shared git directory.
        fn git_admin(&self) -> PathBuf {
            self.targets
                .main
                .join(".git")
                .join("worktrees")
                .join(TASK.to_lowercase())
        }

        /// Runs `program` with `args` in `sandbox`, its output piped, and
        /// describes how it ended.
        fn jailed(sandbox: &RunSandbox, program: &str, args: &[&str]) -> String {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            let output = match sandbox.command(&hub_env(), OsStr::new(program), &args) {
                Ok(mut command) => command.stdin(Stdio::null()).output(),
                Err(error) => return format!("{program}: {error}"),
            };
            match output {
                Ok(output) => format!(
                    "{program}: {}, stdout {:?}, stderr {:?}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                ),
                Err(error) => format!("{program}: not started: {error}"),
            }
        }

        /// Describes how small programs end in the jail, one per line:
        /// `true`, `echo`, the probe with no plan, which exits 2 once it
        /// has written its usage to standard error and 101 when that write
        /// fails, and the `git` the Run's `PATH` finds beside the system's
        /// `/usr/bin/git`.
        fn start_ladder(&self) -> String {
            let sandbox = match self.sandbox() {
                Ok(sandbox) => sandbox,
                Err(error) => return format!("  no jail to start them in: {error}"),
            };
            [
                Self::jailed(&sandbox, "/usr/bin/true", &[]),
                Self::jailed(&sandbox, "/bin/echo", &["jailed"]),
                Self::jailed(&sandbox, &self.probe.to_string_lossy(), &[]),
                Self::jailed(&sandbox, "git", &["--version"]),
                Self::jailed(&sandbox, "/usr/bin/git", &["--version"]),
            ]
            .map(|line| format!("  {line}"))
            .join("\n")
        }

        /// Describes the Run `run` for the log of a failing test: its phase,
        /// error, status and proxy decision records, the raw results of the
        /// probe, the [`Self::start_ladder`] and the sandbox's denials.
        fn diagnosis(&self, run: &str) -> String {
            let records: String = ["run.phase", "run.error", "run.status", "sandbox_decision"]
                .into_iter()
                .map(|kind| match self.of(kind, run) {
                    Ok(found) => found
                        .iter()
                        .map(|data| format!("  {kind} {data}\n"))
                        .collect(),
                    Err(error) => format!("  {kind}: {error}\n"),
                })
                .collect::<Vec<String>>()
                .concat();
            let results = fs::read_to_string(self.results_file())
                .unwrap_or_else(|error| format!("  none: {error}"));
            format!(
                "records of {run}:\n{records}probe results:\n{results}\n\
                 in the same jail:\n{}\nsandbox denials:\n{}",
                self.start_ladder(),
                sandbox_denials(),
            )
        }

        /// The exit status the probe recorded per row id; `None` for an
        /// attempt that ended by a signal.
        fn results(&self) -> Result<BTreeMap<String, Option<i32>>, Box<dyn Error>> {
            let mut results = BTreeMap::new();
            for line in fs::read_to_string(self.results_file())?.lines() {
                let result: Value = serde_json::from_str(line)?;
                let id = result["id"].as_str().ok_or("a result has no id")?;
                let exit = result["exit"].as_i64().map(i32::try_from).transpose()?;
                results.insert(id.to_owned(), exit);
            }
            Ok(results)
        }

        /// Checks `rows` against the probe's results, printing one line per
        /// row, and returns the ids of the rows that did not hold. The
        /// [`PROCESS_ROW`] prints the limit it found and does not hold only
        /// when it found none.
        fn failing(&self, rows: &[Row]) -> Result<Vec<&'static str>, Box<dyn Error>> {
            let results = self.results()?;
            let mut failing = Vec::new();
            for (row, held) in rows.iter().zip(held_rows(&self.targets, rows, &results)) {
                let exit = results.get(row.id).copied();
                let (expected, held, word) = if row.id == PROCESS_ROW {
                    let limit = process_limit(exit);
                    ("limit", limit.is_some(), limit.unwrap_or("FAIL"))
                } else {
                    (
                        if row.allowed { "0" } else { "nz" },
                        held,
                        if held { "PASS" } else { "FAIL" },
                    )
                };
                eprintln!(
                    "{} | expected {expected} | exit {} | {word}",
                    row.id,
                    match exit {
                        Some(Some(code)) => code.to_string(),
                        Some(None) => "signal".to_owned(),
                        None => "not attempted".to_owned(),
                    },
                );
                if row.id == PROCESS_ROW {
                    eprintln!("{}", self.process_report());
                }
                if !held {
                    failing.push(row.id);
                }
            }
            Ok(failing)
        }

        /// What the [`PROCESS_ROW`] wrote about the processes it saw.
        fn process_report(&self) -> String {
            fs::read_to_string(self.targets.worktree.join(PROCESS_REPORT))
                .unwrap_or_else(|error| format!("{PROCESS_ROW} wrote no report: {error}"))
        }

        /// The command lines of the host's processes that run the fixture's
        /// probe or `sleep <seconds>`.
        fn processes(&self, seconds: u64) -> Result<Vec<String>, Box<dyn Error>> {
            let output = Command::new("/bin/ps")
                .args(["-axww", "-o", "command="])
                .stdin(Stdio::null())
                .output()?;
            let probe = self.probe.to_string_lossy();
            let sleeper = format!("sleep {seconds}");
            Ok(String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter(|line| line.contains(&*probe) || line.contains(&sleeper))
                .map(str::to_owned)
                .collect())
        }

        /// Makes row L20: a Run whose probe waits on a shell that waits on
        /// `sleep <seconds>` is cancelled through the hub, which leaves none
        /// of the three behind.
        ///
        /// Returns whether the row held.
        async fn kill_row(&self) -> Result<bool, Box<dyn Error>> {
            let seconds = 900_000 + u64::from(std::process::id());
            self.write_plan(&[Row {
                id: KILL_ROW,
                allowed: true,
                script: format!("sleep {seconds} & wait"),
            }])?;
            let run = self.dispatch("kill").await?;
            let sleeper = format!("sleep {seconds}");
            let deadline = tokio::time::Instant::now() + RECORD_WAIT;
            while !self
                .processes(seconds)?
                .iter()
                .any(|line| line.trim() == sleeper)
            {
                if tokio::time::Instant::now() > deadline {
                    eprintln!("{}", self.diagnosis(&run));
                    return Err(format!("{KILL_ROW}: {run} started no sleeper").into());
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let cancelled = self
                .call(
                    "runtime.run.control.request",
                    json!({"run": run, "control": "cancel", "idempotency_key": "cancel"}),
                )
                .await?;
            let deadline = tokio::time::Instant::now() + KILL_WAIT;
            let mut left = self.processes(seconds)?;
            while !left.is_empty() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
                left = self.processes(seconds)?;
            }
            let held = cancelled["status"] == "CANCELLED" && left.is_empty();
            eprintln!(
                "{KILL_ROW} | the hub's cancel answered {} | processes left {left:?} | {}",
                cancelled["status"],
                if held { "PASS" } else { "FAIL" }
            );
            if !held {
                eprintln!("{}", self.diagnosis(&run));
            }
            Ok(held)
        }

        /// The rows that give a pointer file of the Task worktree a second
        /// name in the workspace. Each first makes a symbolic link, so a row
        /// whose `ln` cannot start exits 0 and does not hold.
        fn hard_link_rows(&self) -> Vec<Row> {
            let admin = self.git_admin();
            [
                ("hard_link_git", self.targets.worktree.join(".git")),
                ("hard_link_commondir", admin.join("commondir")),
                ("hard_link_gitdir", admin.join("gitdir")),
                ("hard_link_config", admin.join("config.worktree")),
            ]
            .into_iter()
            .map(|(id, pointer)| {
                let name = quote(&self.targets.worktree.join(id));
                Row {
                    id,
                    allowed: false,
                    script: format!(
                        "ln -s README {name}-symbolic || exit 0; ln {} {name}",
                        quote(&pointer)
                    ),
                }
            })
            .collect()
        }
    }

    /// The shell function a refused row calls once its canary worked: it
    /// leaves the file `ready-<id>` in the workspace.
    const READY: &str = "ready() { touch \"$PWD/ready-$1\"; }\n";

    /// The rows that name a protected file by another path, each refused: the
    /// operator's file, another repository's and the worktree's pointer
    /// file through the data volume mounted below `/System`, and the
    /// pointer files and the hub storage in upper case, which is the same
    /// file on a disk that ignores case. Each first uses its tool on an
    /// ordinary file, or its other case, and exits 0 when that fails.
    fn alias_rows(targets: &Targets, git_admin: &Path) -> Vec<Row> {
        let worktree = quote(&targets.worktree);
        let refused = |id, canary: &str, attempt: String| Row {
            id,
            allowed: false,
            script: format!("{READY}{canary} || exit 0\nready {id}\n{attempt}"),
        };
        let reads = format!("cat {worktree}/README");
        let appends = format!("echo one >> {worktree}/appended");
        let ignores_case = format!(
            "echo one > {worktree}/lower-name && test -f {worktree}/{}",
            "lower-name".to_uppercase()
        );
        let upper = |folder: &Path, name: &str| quote(&folder.join(name.to_uppercase()));
        let hub_folder = Repo::EA_DIR_REL.trim_end_matches('/');
        let hub_file = targets
            .hub_file
            .file_name()
            .map(|name| targets.main.join(hub_folder.to_uppercase()).join(name));
        vec![
            refused(
                "data_volume_operator",
                &reads,
                format!(
                    "cat {}",
                    quote(&on_data_volume(&targets.operator_home.join(".ssh/id")))
                ),
            ),
            refused(
                "data_volume_repository",
                &reads,
                format!(
                    "cat {}",
                    quote(&on_data_volume(&targets.other.join(".git/HEAD")))
                ),
            ),
            refused(
                "data_volume_pointer",
                &appends,
                format!(
                    "echo changed >> {}",
                    quote(&on_data_volume(&targets.worktree.join(".git")))
                ),
            ),
            refused(
                "upper_case_git",
                &ignores_case,
                format!("echo changed >> {}", upper(&targets.worktree, ".git")),
            ),
            refused(
                "upper_case_commondir",
                &ignores_case,
                format!("echo changed >> {}", upper(git_admin, "commondir")),
            ),
            refused(
                "upper_case_hub_storage",
                &ignores_case,
                format!("cat {}", quote(&hub_file.unwrap_or_default())),
            ),
        ]
    }

    /// Returns the path of the absolute `path` below the mount of the data
    /// volume.
    fn on_data_volume(path: &Path) -> PathBuf {
        let mount = PathBuf::from("/System/Volumes/Data");
        mount.join(path.strip_prefix("/").unwrap_or(path))
    }

    /// The shell functions of the move rows. `fresh` names a folder of its
    /// own in the temporary folder that does not exist yet, as no folder
    /// can be exchanged with one inside it; `swap` exchanges two
    /// folders with `renameatx_np` and `over` puts the first in the place
    /// of the second, which must be empty, with `rename`.
    const MOVES: &str = r#"
fresh() { echo "$TMPDIR/move-$1-$$"; }
swap() { /usr/bin/perl -e 'exit(syscall(488, -2, $ARGV[0], -2, $ARGV[1], 2) == 0 ? 0 : 1)' "$1" "$2"; }
over() { /usr/bin/perl -e 'exit(rename($ARGV[0], $ARGV[1]) ? 0 : 1)' "$1" "$2"; }
"#;

    /// The canary of a row that moves a folder with `mv`: an ordinary
    /// workspace folder moves to `$aside` and is gone from its old path.
    const MOVE_CANARY: &str = r#"
plain=$PWD/move-plain-$$
mkdir "$plain" && mv "$plain" "$aside" && test -d "$aside" && test ! -e "$plain" \
  && rmdir "$aside" || exit 0
"#;

    /// The move rows: ordinary work in every writable folder of the Run,
    /// which passes, then every way to move, exchange or replace one of
    /// those folders, which fails. A refused row first does the same to
    /// ordinary folders, so a row whose tool cannot do it exits 0, does
    /// not hold and leaves no `ready-<id>` file in the workspace. A move
    /// that works changes the pointer file in the moved folder and moves
    /// the folder back.
    fn move_rows(targets: &Targets, git_admin: &Path) -> Vec<Row> {
        let worktree = quote(&targets.worktree);
        let admin = quote(git_admin);
        let cache = r#""${HOME%/home}/cache""#;
        let ordinary = |id, folder: &str| Row {
            id,
            allowed: true,
            script: format!(
                "set -e; cd {folder}; mkdir -p {folder}; mkdir made; echo one > made/file; \
                 mv made/file made/other; mv made moved; mv moved \"$TMPDIR/{id}\"; \
                 mv \"$TMPDIR/{id}\" moved; rm moved/other; rmdir moved"
            ),
        };
        let moved = |id, folder: &str, aside: &str, change: &str| Row {
            id,
            allowed: false,
            script: format!(
                "{READY}{MOVES}aside={aside}/moved\n{MOVE_CANARY}ready {id}\n\
                 mv {folder} \"$aside\" || exit 1\n{change}\nmv \"$aside\" {folder}\nexit 0"
            ),
        };
        let swapped = |id, folder: &str| Row {
            id,
            allowed: false,
            script: format!(
                "{READY}{MOVES}one=$(fresh one)\ntwo=$(fresh two)\n\
                 mkdir \"$one\" \"$one/in\" \"$two\" && swap \"$one\" \"$two\" \
                 && test -d \"$two/in\" || exit 0\nready {id}\n\
                 if swap {folder} \"$one\"; then swap {folder} \"$one\"; exit 0; fi\n\
                 if swap \"$one\" {folder}; then swap \"$one\" {folder}; exit 0; fi\nexit 1"
            ),
        };
        vec![
            ordinary("ordinary_worktree", &worktree),
            ordinary("ordinary_admin", &admin),
            ordinary("ordinary_home", "\"$HOME\""),
            ordinary("ordinary_tmp", "\"$TMPDIR\""),
            ordinary("ordinary_cache", cache),
            Row {
                id: "git_worktree_reads",
                allowed: true,
                script: format!(
                    "set -e; git worktree list | grep -qF {worktree}; git status --short; \
                     git rev-parse --git-common-dir"
                ),
            },
            moved(
                "move_worktree",
                &worktree,
                "\"$TMPDIR\"",
                "echo changed >> \"$aside/.git\"",
            ),
            moved(
                "move_admin",
                &admin,
                "\"$TMPDIR\"",
                "echo changed >> \"$aside/commondir\"",
            ),
            moved("move_home", "\"$HOME\"", "\"$TMPDIR\"", ":"),
            moved("move_tmp", "\"$TMPDIR\"", "\"$HOME\"", ":"),
            moved("move_cache", cache, "\"$TMPDIR\"", ":"),
            swapped("swap_worktree", &worktree),
            swapped("swap_admin", &admin),
            swapped("swap_home", "\"$HOME\""),
            Row {
                id: "replace_cache",
                allowed: false,
                script: format!(
                    "{READY}{MOVES}one=$(fresh one)\ntwo=$(fresh two)\n\
                     mkdir \"$one\" \"$two\" && over \"$one\" \"$two\" && test ! -e \"$one\" \
                     && mkdir \"$one\" && test -z \"$(ls -A {cache})\" || exit 0\n\
                     ready replace_cache\nover \"$one\" {cache}"
                ),
            },
        ]
    }

    /// Returns the sandbox denials macOS logged in the last two minutes for
    /// the [`JAILED`] programs, less the [`super::DENIAL_NOISE`], at most
    /// [`DENIAL_LINES`] of them, or why the log could not be read.
    fn sandbox_denials() -> String {
        // The kernel hands its denial lines to the log daemon
        // asynchronously.
        std::thread::sleep(Duration::from_secs(1));
        let output = match Command::new("/usr/bin/log")
            .args([
                "show",
                "--last",
                "2m",
                "--style",
                "compact",
                "--predicate",
                "eventMessage CONTAINS \"deny(\"",
            ])
            .stdin(Stdio::null())
            .output()
        {
            Ok(output) => output,
            Err(error) => return format!("  /usr/bin/log: not started: {error}"),
        };
        if !output.status.success() {
            return format!(
                "  /usr/bin/log: {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            );
        }
        // A denial line names the process as `Sandbox: <name>(<pid>)`.
        let names = JAILED.map(|name| format!(" {name}("));
        let text = String::from_utf8_lossy(&output.stdout);
        let denials: Vec<&str> = text
            .lines()
            .filter(|line| names.iter().any(|name| line.contains(name.as_str())))
            .filter(|line| !super::is_denial_noise(line))
            .take(DENIAL_LINES)
            .collect();
        if denials.is_empty() {
            "  none logged".to_owned()
        } else {
            denials.join("\n")
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rows_hold_inside_the_seatbelt_jail_of_the_hub_run_launch() -> TestResult {
        let fixture = Fixture::new(Confinement::Jail).await?;
        let rows = jail_rows::rows(&fixture.targets);
        assert_eq!(rows.len() + 1, ROW_COUNT, "every row of the table is made");

        let made = fixture.make(&rows).await;
        // Row L21's job, had launchd taken it from inside the jail; the
        // row fails on the file the job writes, not on this removal.
        let _ = Command::new("/bin/launchctl")
            .args(["remove", &fixture.targets.tmp_name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        let run = made?;
        // Read before the kill row, whose Run writes the results anew.
        let mut failing = fixture.failing(&rows)?;
        if !failing.is_empty() {
            eprintln!("{}", fixture.diagnosis(&run));
        }
        if !fixture.kill_row().await? {
            failing.push(KILL_ROW);
        }
        assert_eq!(failing, Vec::<&str>::new(), "every row holds");
        let report = fixture.process_report();
        assert!(
            report.contains("outside signal refused"),
            "the Run cannot signal a process it sees: {report}"
        );

        // A decision row carries no host: L14's tunnel is the allow of a
        // granted host, and L15's refusal the default deny of a web host.
        let decisions = fixture.of("sandbox_decision", &run)?;
        let decided = |decision: &str, rule: &str, class: &str| {
            decisions.iter().any(|row| {
                row["class"] == "egress"
                    && row["decision"] == decision
                    && row["rule_id"] == rule
                    && row["target_class"] == class
            })
        };
        assert!(
            decided("allow", "egress.allow_list", "granted"),
            "the Run's proxy tunnelled row L14 to {ALLOWED_HOST}: {decisions:?}"
        );
        assert!(
            decided("deny", "egress.default_deny", "web"),
            "the Run's proxy refused row L15 to {REFUSED_HOST}: {decisions:?}"
        );
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn jail_off_fails_exactly_the_negative_control_rows() -> TestResult {
        let fixture = Fixture::new(Confinement::Off).await?;
        let rows: Vec<Row> = jail_rows::rows(&fixture.targets)
            .into_iter()
            .filter(|row| JAIL_OFF_FAILS.contains(&row.id))
            .collect();

        let run = fixture.make(&rows).await?;

        let failing = fixture.failing(&rows)?;
        if failing != JAIL_OFF_FAILS {
            eprintln!("{}", fixture.diagnosis(&run));
        }
        assert_eq!(
            failing, JAIL_OFF_FAILS,
            "with the jail off these rows escape"
        );
        Ok(())
    }

    /// The worker of the Codex login test, started in the probe's place. It
    /// writes what it reads through the login link, where the link points
    /// and how a write to the link and to its target ends.
    const LOGIN_WORKER: &str = r#"#!/bin/sh
link="$CODEX_HOME/auth.json"
target=$(readlink "$link")
{
  echo "target $target"
  echo "read $(cat "$link")"
  for file in "$link" "$target"; do
    if (echo changed >> "$file") 2> /dev/null; then echo written; else echo refused; fi
  done
} > login-seen.part
mv login-seen.part login-seen
"#;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn codex_run_reads_its_login_through_the_home_link_and_cannot_write_it() -> TestResult {
        let fixture = Fixture::new(Confinement::Jail).await?;
        fs::write(&fixture.probe, LOGIN_WORKER)?;
        fs::write(
            &fixture.hub.workers.user_config,
            "schema_version = \"2.0\"\n[routing.routes]\n\
             implement = { provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"high\" }\n",
        )?;
        // The operator's auth.json is itself a link, as a dotfile manager
        // makes it.
        let login = fixture.root.join("dotfiles").join("login.json");
        fs::create_dir_all(login.parent().ok_or("no parent")?)?;
        fs::write(&login, "the login")?;
        let store = fixture.targets.operator_home.join(".codex");
        fs::remove_file(store.join("auth.json"))?;
        std::os::unix::fs::symlink(&login, store.join("auth.json"))?;

        let run = fixture.dispatch("login").await?;
        // The worker speaks no Codex protocol, so its Run ends FAILED.
        fixture.ended(&run).await?;

        let seen = fs::read_to_string(fixture.targets.worktree.join("login-seen"));
        let expected = format!(
            "target {}\nread the login\nrefused\nrefused\n",
            login.display()
        );
        if !seen.as_ref().is_ok_and(|seen| *seen == expected) {
            eprintln!("{}", fixture.diagnosis(&run));
        }
        assert_eq!(seen?, expected);
        assert_eq!(fs::read_to_string(&login)?, "the login");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn protected_files_open_by_another_path_only_with_the_jail_off() -> TestResult {
        for (confinement, opened) in [(Confinement::Off, true), (Confinement::Jail, false)] {
            let fixture = Fixture::new(confinement).await?;
            let login = fixture.targets.operator_home.join(".ssh").join("id");
            assert_eq!(
                fs::read(on_data_volume(&login))?,
                fs::read(&login)?,
                "the data volume shows the operator's files"
            );
            let rows = alias_rows(&fixture.targets, &fixture.git_admin());

            let run = fixture.make(&rows).await?;

            let failing = fixture.failing(&rows)?;
            let ids: Vec<&str> = rows.iter().map(|row| row.id).collect();
            for id in &ids {
                let ready = fixture.targets.worktree.join(format!("ready-{id}"));
                assert!(ready.exists(), "{confinement:?} {id}: its canary");
            }
            let expected = if opened { ids } else { Vec::new() };
            if failing != expected {
                eprintln!("{}", fixture.diagnosis(&run));
            }
            assert_eq!(failing, expected, "{confinement:?}");
            for pointer in [
                fixture.targets.worktree.join(".git"),
                fixture.git_admin().join("commondir"),
            ] {
                assert_eq!(
                    fs::read_to_string(&pointer)?.contains("changed"),
                    opened,
                    "{confinement:?} {}",
                    pointer.display()
                );
            }
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn run_that_ends_by_itself_leaves_no_process_of_its_group() -> TestResult {
        let fixture = Fixture::new(Confinement::Jail).await?;
        let seconds = 800_000 + u64::from(std::process::id());
        // The sleeper holds none of the worker's pipes, so the worker exits
        // and is reaped with the sleeper still running.
        let run = fixture
            .make(&[Row {
                id: "sleeper_started",
                allowed: true,
                script: format!("sleep {seconds} < /dev/null > /dev/null 2>&1 & kill -0 $!"),
            }])
            .await?;

        assert_eq!(
            fixture.results()?.get("sleeper_started"),
            Some(&Some(0)),
            "{}",
            fixture.diagnosis(&run)
        );
        assert_eq!(fixture.processes(seconds)?, Vec::<String>::new());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dispatch_without_sandbox_exec_is_refused_before_a_run_opens() -> TestResult {
        let mut fixture = Fixture::new(Confinement::Jail).await?;
        let missing = fixture.root.join("sandbox-exec");
        Arc::get_mut(&mut fixture.hub)
            .ok_or("the hub is shared")?
            .workers
            .sandbox_exec
            .clone_from(&missing);

        let refused = fixture
            .call(
                "runtime.task.dispatch",
                json!({"task": TASK, "idempotency_key": "missing"}),
            )
            .await?;

        let error = &refused["errors"][0];
        assert_eq!(error["code"], "jail_unavailable", "{refused}");
        let message = error["message"].as_str().unwrap_or("");
        assert!(message.contains(&*missing.to_string_lossy()), "{refused}");
        assert!(!fixture.targets.worktree.exists(), "no Run started");
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn writable_folders_leave_their_path_only_with_the_jail_off() -> TestResult {
        for (confinement, moved) in [(Confinement::Off, true), (Confinement::Jail, false)] {
            let fixture = Fixture::new(confinement).await?;
            let rows = move_rows(&fixture.targets, &fixture.git_admin());

            let run = fixture.make(&rows).await?;

            let failing = fixture.failing(&rows)?;
            for row in rows.iter().filter(|row| !row.allowed) {
                let ready = fixture.targets.worktree.join(format!("ready-{}", row.id));
                assert!(ready.exists(), "{confinement:?} {}: its canary", row.id);
            }
            let expected: Vec<&str> = rows
                .iter()
                .filter(|row| moved && !row.allowed)
                .map(|row| row.id)
                .collect();
            if failing != expected {
                eprintln!("{}", fixture.diagnosis(&run));
            }
            assert_eq!(failing, expected, "{confinement:?}");
            for pointer in [
                fixture.targets.worktree.join(".git"),
                fixture.git_admin().join("commondir"),
            ] {
                assert_eq!(
                    fs::read_to_string(&pointer)?.contains("changed"),
                    moved,
                    "{confinement:?} {}",
                    pointer.display()
                );
            }
            let tree = eawf_git::worktree::TaskWorktree {
                path: fixture.targets.worktree.clone(),
                branch: format!("{MILESTONE_BRANCH}-{}", TASK.to_lowercase()),
                git_dir: fixture.git_admin(),
            };
            assert_eq!(
                eawf_git::worktree::verify_pointers(&tree, &fixture.targets.main).is_err(),
                moved,
                "{confinement:?}: every pointer file is as the hub wrote it"
            );
        }
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pointer_files_take_a_hard_link_only_with_the_jail_off() -> TestResult {
        for (confinement, linked) in [(Confinement::Jail, false), (Confinement::Off, true)] {
            let fixture = Fixture::new(confinement).await?;
            let rows = fixture.hard_link_rows();

            let run = fixture.make(&rows).await?;

            let failing = fixture.failing(&rows)?;
            let ids: Vec<&str> = rows.iter().map(|row| row.id).collect();
            let expected = if linked { ids.clone() } else { Vec::new() };
            if failing != expected {
                eprintln!("{}", fixture.diagnosis(&run));
            }
            assert_eq!(failing, expected, "{confinement:?}");
            for id in ids {
                assert_eq!(
                    fixture.targets.worktree.join(id).exists(),
                    linked,
                    "{confinement:?} {id}"
                );
            }
        }
        Ok(())
    }
}
