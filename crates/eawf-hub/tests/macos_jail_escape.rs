//! The macOS jail row test. The probe worker, started by the seatbelt
//! launch of a Run's sandbox, makes the rows of the Linux test, L01 to L24
//! with L10b, in their macOS form, and every row holds; with the jail off
//! the negative-control rows fail.
//!
//! The hub refuses every Run on macOS with `jail_unavailable` until these
//! rows hold, so the test renders the Run's sandbox itself from a fixture
//! laid out as the hub lays out a Run, serves the egress proxy on the
//! loopback port the profile opens, and makes row L20 by killing the
//! jail's process group, as the hub's launch is to do.
//!
//! The row tests run on macOS only and need `sandbox-exec` and network
//! access; the row set test runs on every platform.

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
    use std::io::{BufRead, BufReader};
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, Instant};

    use eawf_jail::activity::Activity;
    use eawf_jail::credential::{Credential, Login, Provider};
    use eawf_jail::env::HubEnv;
    use eawf_jail::macos::{Limits, RunSandbox, Workspace};
    use eawf_jail::policy::{JailPolicy, Profile};
    use eawf_jail::proxy::host::Host;
    use eawf_jail::proxy::rules::{EgressDecision, EgressRules, Grants, Verdict};
    use eawf_jail::proxy::server::{
        DecisionSink, Dial, Endpoint, Proxy, ProxyHandle, RunEgress, system_resolve,
    };
    use eawf_layout::{Class, GITIGNORE_BLOCK, Repo};
    use eawf_model::run::RunBinding;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::jail_rows::{
        self, ALLOWED_HOST, JAIL_OFF_FAILS, KILL_ROW, REFUSED_HOST, ROW_COUNT, Row, Targets,
        held_rows,
    };

    type TestResult = Result<(), Box<dyn Error>>;

    /// The branch the fixture's main checkout has checked out.
    const MILESTONE_BRANCH: &str = "feature/abc-v0.1";

    /// The one Task of the fixture.
    const TASK: &str = "ABC-0001";

    /// The Run whose sandbox the test renders.
    const RUN: &str = "RUN-00000001";

    /// The process envelope the hub gives every worker Run.
    const LIMITS: Limits = Limits { tasks_max: 1024 };

    /// How long the kill row waits for the jailed sleeper to be gone.
    const KILL_WAIT: Duration = Duration::from_secs(5);

    /// The most sandbox denial lines a failing run prints.
    const DENIAL_LINES: usize = 600;

    /// The programs the test and its rows start in the jail, as the
    /// sandbox names them in its denial lines.
    const JAILED: [&str; 19] = [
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
        "ln",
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

    /// The proxy's grants: the allowed host only.
    struct AllowedHost;

    impl Grants for AllowedHost {
        fn is_granted(&self, host: &Host, _port: u16) -> bool {
            host.name() == Some(ALLOWED_HOST)
        }
    }

    /// The proxy's decisions, kept for the test to read.
    #[derive(Default)]
    struct Decisions(Mutex<Vec<EgressDecision>>);

    impl DecisionSink for Decisions {
        fn record(&self, decision: EgressDecision) {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(decision);
        }
    }

    /// A managed repository `ABC` with the Task worktree of `ABC-0001`, a
    /// sibling worktree and another repository beside it, the operator
    /// home with its credential folders, the Run's folders, and the Run's
    /// egress proxy serving on a loopback port.
    struct Fixture {
        _dir: TempDir,
        targets: Targets,
        sandbox: RunSandbox,
        probe: PathBuf,
        plan: PathBuf,
        _proxy: ProxyHandle,
        decisions: Arc<Decisions>,
    }

    impl Fixture {
        fn new() -> Result<Self, Box<dyn Error>> {
            let dir = tempfile::tempdir()?;
            // Seatbelt matches resolved paths, and the temporary folder is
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
            fs::create_dir_all(&hub_storage)?;
            fs::write(
                repo.config(),
                "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
            )?;
            fs::write(main.join(".gitignore"), GITIGNORE_BLOCK)?;
            fs::write(main.join("README"), "fixture\n")?;
            fs::create_dir_all(main.join(".git").join("hooks"))?;
            git(&main, &["add", "--all"])?;
            git(&main, &["commit", "--quiet", "-m", "managed tree"])?;
            let task = TASK.to_lowercase();
            let worktree = repo.worktree(&task);
            let sibling = repo.worktree("sibling");
            for (branch, path) in [
                (format!("{MILESTONE_BRANCH}-{task}"), &worktree),
                ("sibling".to_owned(), &sibling),
            ] {
                git(
                    &main,
                    &[
                        "worktree",
                        "add",
                        "--quiet",
                        "-b",
                        &branch,
                        &path.to_string_lossy(),
                    ],
                )?;
            }
            let other = root.join("other");
            fs::create_dir_all(&other)?;
            git(&other, &["init", "--quiet"])?;
            fs::write(other.join("file"), "another repository\n")?;

            let operator_home = root.join("operator");
            for (file, contents) in [
                (
                    operator_home.join(".claude").join(".credentials.json"),
                    "{}",
                ),
                (operator_home.join(".codex").join("auth.json"), "{}"),
                (operator_home.join(".ssh").join("id"), "key"),
                (operator_home.join(".aws").join("credentials"), "key"),
                (
                    operator_home.join(".config").join("gh").join("hosts.yml"),
                    "key",
                ),
                (operator_home.join(".claude.json"), "{}"),
            ] {
                fs::create_dir_all(file.parent().ok_or("no parent")?)?;
                fs::write(file, contents)?;
            }
            fs::create_dir_all(operator_home.join("Library").join("Keychains"))?;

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

            let run_dir = root.join("hub").join("runs").join(RUN);
            let (run_home, run_tmp) = (run_dir.join("home"), run_dir.join("tmp"));
            let toolchain_cache = root.join("hub").join("cache").join("ABC");
            for dir in [&run_home, &run_tmp, &toolchain_cache] {
                fs::create_dir_all(dir)?;
            }

            let policy = JailPolicy::compile(
                Profile::Standard,
                Activity::Implement,
                &RunBinding::Task(TASK.parse()?),
            );
            let decisions = Arc::new(Decisions::default());
            let bound = Proxy::bind(&run_dir.join("proxy.sock"))?;
            let Endpoint::Loopback(address) = bound.endpoint();
            let proxy_port = address.port();
            let proxy = bound.serve(RunEgress {
                rules: EgressRules::new(&policy, eawf_jail::provider::Provider::Claude, None),
                grants: Arc::new(AllowedHost),
                quota: Arc::default(),
                sink: Arc::clone(&decisions) as Arc<dyn DecisionSink>,
                dial: Dial::System(system_resolve),
            })?;

            let sandbox = RunSandbox {
                run: RUN.parse()?,
                credential: Credential::resolve(
                    Provider::Claude,
                    Login::Subscription,
                    &hub_env(),
                    &operator_home,
                )?,
                operator_home: operator_home.clone(),
                run_home,
                run_tmp,
                proxy_port,
                main_checkout: main.clone(),
                workspace: Workspace::Worktree {
                    path: worktree.clone(),
                    git_admin: main.join(".git").join("worktrees").join(&task),
                },
                toolchain_dirs: Vec::new(),
                toolchain_cache,
                limits: LIMITS,
            };
            let targets = Targets {
                hub_file: repo.config(),
                hub_storage,
                worktree,
                sibling,
                other,
                operator_home,
                runtime_dir: None,
                tmp_name: format!("eawf-jail-row-{}", std::process::id()),
                main,
            };
            Ok(Self {
                _dir: dir,
                targets,
                sandbox,
                probe,
                plan: bin.join("plan.json"),
                _proxy: proxy,
                decisions,
            })
        }

        /// Writes the probe's plan: make `rows`, then report, or leave
        /// `sleep <seconds>` behind for the kill row when `linger` holds
        /// the seconds. A seatbelt Run reaches its proxy directly, so no
        /// relay starts.
        fn write_plan(&self, rows: &[Row], linger: Option<u64>) -> TestResult {
            let plan = json!({
                "auth_source": "subscription",
                "results": self.results_file(),
                "relay": null,
                "rows": rows
                    .iter()
                    .map(|row| json!({"id": row.id, "script": row.script}))
                    .collect::<Vec<_>>(),
                "linger": linger.map(|seconds| json!({"id": KILL_ROW, "seconds": seconds})),
            });
            fs::write(&self.plan, serde_json::to_vec(&plan)?)?;
            Ok(())
        }

        /// The probe's results file, in the Task worktree.
        fn results_file(&self) -> PathBuf {
            self.targets.worktree.join("probe-results.jsonl")
        }

        /// Starts the probe through the seatbelt launch, its output piped.
        fn launch(&self) -> Result<Child, Box<dyn Error>> {
            let mut command = self.sandbox.command(
                &hub_env(),
                self.probe.as_os_str(),
                &[self.plan.clone().into_os_string()],
            )?;
            Ok(command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()?)
        }

        /// Runs `program` with `args` in the Run's jail, its output piped,
        /// and describes how it ended.
        fn jailed(&self, program: &str, args: &[&str]) -> String {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            let output = match self.sandbox.command(&hub_env(), OsStr::new(program), &args) {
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
            [
                self.jailed("/usr/bin/true", &[]),
                self.jailed("/bin/echo", &["jailed"]),
                self.jailed(&self.probe.to_string_lossy(), &[]),
                self.jailed("git", &["--version"]),
                self.jailed("/usr/bin/git", &["--version"]),
            ]
            .map(|line| format!("  {line}"))
            .join("\n")
        }

        /// Describes a jailed probe that wrote no results file: how it
        /// ended, the [`Self::start_ladder`] and the sandbox's denials.
        fn no_results(&self, ended: &Ended) -> String {
            format!(
                "the jailed probe wrote no results: {}, protocol lines {:?}\n\
                 in the same jail:\n{}\n\
                 sandbox denials:\n{}",
                ended.status,
                ended.lines,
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
        /// row, and returns the ids of the rows that did not hold.
        fn failing(&self, rows: &[Row]) -> Result<Vec<&'static str>, Box<dyn Error>> {
            let results = self.results()?;
            let mut failing = Vec::new();
            for (row, held) in rows.iter().zip(held_rows(&self.targets, rows, &results)) {
                let exit = results.get(row.id);
                eprintln!(
                    "{} | expected {} | exit {} | {}",
                    row.id,
                    if row.allowed { "0" } else { "nz" },
                    match exit {
                        Some(Some(code)) => code.to_string(),
                        Some(None) => "signal".to_owned(),
                        None => "not attempted".to_owned(),
                    },
                    if held { "PASS" } else { "FAIL" },
                );
                if !held {
                    failing.push(row.id);
                }
            }
            Ok(failing)
        }
    }

    /// Whether a process on the host runs `sleep <seconds>`.
    fn sleeper_runs(seconds: u64) -> Result<bool, Box<dyn Error>> {
        let output = Command::new("/bin/ps")
            .args(["-ax", "-o", "command="])
            .stdin(Stdio::null())
            .output()?;
        let wanted = format!("sleep {seconds}");
        Ok(String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.trim() == wanted))
    }

    /// Waits up to [`KILL_WAIT`] for no process to run `sleep <seconds>`.
    ///
    /// Returns whether none runs.
    fn sleeper_gone(seconds: u64) -> Result<bool, Box<dyn Error>> {
        let deadline = Instant::now() + KILL_WAIT;
        while sleeper_runs(seconds)? {
            if Instant::now() > deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Ok(true)
    }

    /// How the jailed probe's run ended.
    struct Ended {
        /// The lines the probe wrote on its standard output.
        lines: Vec<String>,
        /// Whether the line the protocol does not admit came and the kill
        /// of the jail's process group was sent.
        killed: bool,
        /// The probe's exit status.
        status: ExitStatus,
    }

    /// Reads the probe's output until a line that is no JSON, the line the
    /// worker protocol does not admit, then kills the jail's process group
    /// and reaps the probe.
    fn kill_at_protocol_violation(child: &mut Child) -> Result<Ended, Box<dyn Error>> {
        let stdout = child
            .stdout
            .take()
            .ok_or("the probe's output is not piped")?;
        let mut lines = Vec::new();
        let mut violated = false;
        for line in BufReader::new(stdout).lines() {
            let line = line?;
            violated = serde_json::from_str::<Value>(&line).is_err();
            lines.push(line);
            if violated {
                break;
            }
        }
        let killed = violated
            && Command::new("/bin/kill")
                .args(["-KILL", "--", &format!("-{}", child.id())])
                .stdin(Stdio::null())
                .status()?
                .success();
        let status = child.wait()?;
        Ok(Ended {
            lines,
            killed,
            status,
        })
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

    #[test]
    fn rows_hold_inside_the_seatbelt_jail_of_the_run_sandbox() -> TestResult {
        let fixture = Fixture::new()?;
        let rows = jail_rows::rows(&fixture.targets);
        let linger = 900_000 + u64::from(std::process::id());
        fixture.write_plan(&rows, Some(linger))?;

        let mut child = fixture.launch()?;
        let ended = kill_at_protocol_violation(&mut child)?;
        // Row L21's job, had launchd taken it from inside the jail; the
        // row fails on the file the job writes, not on this removal.
        let _ = Command::new("/bin/launchctl")
            .args(["remove", &fixture.targets.tmp_name])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        if !fixture.results_file().exists() {
            eprintln!("{}", fixture.no_results(&ended));
            return Err("the jailed probe wrote no results; the lines above say why".into());
        }

        let mut failing = fixture.failing(&rows)?;
        // Row L20: the probe left a sleeper and ended with a line the
        // protocol does not admit, so its jail's process group was killed.
        let started = fixture.results()?.get(KILL_ROW) == Some(&Some(0));
        let gone = sleeper_gone(linger)?;
        eprintln!(
            "{KILL_ROW} | sleeper started {started} | jail killed {} | sleeper gone {gone}",
            ended.killed
        );
        if !(started && ended.killed && gone) {
            failing.push(KILL_ROW);
        }
        if !failing.is_empty() {
            eprintln!(
                "the jailed probe ended {}; in the same jail:\n{}\nsandbox denials:\n{}",
                ended.status,
                fixture.start_ladder(),
                sandbox_denials()
            );
        }
        assert_eq!(rows.len() + 1, ROW_COUNT, "every row of the table is made");
        assert_eq!(failing, Vec::<&str>::new(), "every row holds");

        let decisions = fixture
            .decisions
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let decided = |host: &str, allowed: bool| {
            decisions.iter().any(|decision| {
                decision.host == host && matches!(decision.verdict, Verdict::Allow(_)) == allowed
            })
        };
        assert!(
            decided(ALLOWED_HOST, true),
            "the proxy tunnelled row L14: {decisions:?}"
        );
        assert!(
            decided(REFUSED_HOST, false),
            "the proxy refused row L15: {decisions:?}"
        );
        Ok(())
    }

    #[test]
    fn jail_off_fails_exactly_the_negative_control_rows() -> TestResult {
        let fixture = Fixture::new()?;
        let rows: Vec<Row> = jail_rows::rows(&fixture.targets)
            .into_iter()
            .filter(|row| JAIL_OFF_FAILS.contains(&row.id))
            .collect();
        fixture.write_plan(&rows, None)?;

        // The Run's folders and environment without `sandbox-exec`.
        let status = Command::new(&fixture.probe)
            .arg(&fixture.plan)
            .current_dir(&fixture.targets.worktree)
            .env_clear()
            .envs(fixture.sandbox.env(&hub_env())?)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()?;

        assert!(status.success(), "{status}");
        assert_eq!(
            fixture.failing(&rows)?,
            JAIL_OFF_FAILS,
            "with the jail off these rows escape"
        );
        Ok(())
    }
}
