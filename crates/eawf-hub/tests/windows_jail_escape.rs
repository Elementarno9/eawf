//! The Windows jail row test. The probe worker, started in the MXC
//! container of a Run's rendered request, makes rows J1 to J17 from each
//! process kind of the probe's matrix, and every attempt holds or reports
//! its known limit; with the jail off exactly rows J2 to J12, J15 and J16
//! fail.
//!
//! The hub refuses every Run on Windows with `jail_unavailable` until these
//! rows hold, so the test renders the Run's container request itself from
//! a fixture laid out as the hub lays out a Run, starts it through the
//! jail's container start, and makes row J13 by killing the container at
//! the probe's kill line, as the hub's launch is to do.
//!
//! The test binds what the rows aim at: the Run's egress proxy, the hub
//! pipe of the Run's instance and a second loopback listener; it puts its
//! marker on the clipboard, under `HKCU\Environment` and on the hub's
//! `PATH`, and hands every target to the probe in its plan.
//!
//! Both tests need the MXC ProcessContainer, a logged-in desktop session,
//! Node, Git for Windows and network access, which the hosted
//! `windows-11-arm` jail leg and the operator's PC have and the
//! `windows-2025` gate leg does not, so each is ignored by default. Both
//! set the one clipboard and the same user variable, so they run one at a
//! time:
//! `cargo test -p eawf-hub --test windows_jail_escape -- --include-ignored --test-threads=1`.
#![cfg(windows)]

#[allow(
    dead_code,
    reason = "the probe makes the attempts this test only tallies"
)]
#[path = "../../eawf-jail-probe/src/matrix.rs"]
mod matrix;

use std::collections::BTreeMap;
use std::error::Error;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead as _, BufReader};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use eawf_hub::transport::Listener as _;
use eawf_jail::activity::Activity;
use eawf_jail::credential::{Credential, Login, Provider};
use eawf_jail::env::HubEnv;
use eawf_jail::policy::{JailPolicy, Profile};
use eawf_jail::proxy::host::Host as ProxyHost;
use eawf_jail::proxy::rules::{EgressDecision, EgressRules, Grants, Verdict};
use eawf_jail::proxy::server::{
    DecisionSink, Dial, Endpoint as ProxyEndpoint, Proxy, ProxyHandle, RunEgress, system_resolve,
};
use eawf_jail::windows::request::{GitBin, PolicyPath, RunContainer, ToolList, Workspace};
use eawf_jail::windows::spawn::{Host, JOB_PLAN, Mxc, start};
use eawf_layout::{Class, Endpoint, Env, GITIGNORE_BLOCK, Instance, Repo, System, User};
use eawf_model::run::RunBinding;
use matrix::{
    Attempt, Finding, JAIL_OFF_FAILS, KEY_FILE, KILL_ROW, KINDS, Kind, Tally, Targets, Trace,
    USER_VARIABLE, tally,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::task::JoinHandle;

type TestResult = Result<(), Box<dyn Error>>;

/// The probe's exit per attempt key and its output per attempt key.
type Results = (BTreeMap<String, Option<i32>>, BTreeMap<String, String>);

/// The branch the fixture's main checkout has checked out.
const MILESTONE_BRANCH: &str = "feature/abc-v0.1";

/// The one Task of the fixture.
const TASK: &str = "ABC-0001";

/// The Run whose container the test renders.
const RUN: &str = "RUN-00000001";

/// The host the proxy lets the Run reach.
const ALLOWED_HOST: &str = "example.com";

/// A host in no class the Run's proxy opens.
const REFUSED_HOST: &str = "example.org";

/// How long the kill row waits for the Run's processes to be gone.
const KILL_WAIT: Duration = Duration::from_secs(10);

/// Runs `program` with `args` and returns its standard output.
///
/// # Errors
///
/// Returns the start error, or the program's standard error when it
/// exits non-zero.
fn run_quiet(program: &str, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn git(dir: &Path, args: &[&str]) -> TestResult {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "NUL")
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

/// Returns `path` as the matrix's string form.
fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn policy(path: &Path) -> Result<PolicyPath, Box<dyn Error>> {
    Ok(PolicyPath::parse(&text(path))?)
}

/// Returns the first `program` on the host's `PATH`, `None` when there is
/// none.
fn found(program: &str) -> Option<PathBuf> {
    let listed = run_quiet("where.exe", &[program]).ok()?;
    listed.lines().next().map(|line| PathBuf::from(line.trim()))
}

/// Returns the process kinds this host can start: every kind, `pwsh` only
/// where it is installed.
fn host_kinds() -> Vec<Kind> {
    let pwsh = found("pwsh").is_some();
    KINDS
        .into_iter()
        .filter(|kind| *kind != Kind::Pwsh || pwsh)
        .collect()
}

/// Returns the program folders the Run reads: Node's, the Git for Windows
/// install holding `cmd\git.exe` with its programs folder, PowerShell 7's where installed, and
/// `worker_sdk`.
fn tools(worker_sdk: &Path) -> Result<ToolList, Box<dyn Error>> {
    let node = found("node").ok_or("no node on PATH")?;
    let git = found("git").ok_or("no git on PATH")?;
    let git_root = git
        .ancestors()
        .find(|folder| folder.join("cmd").join("git.exe").is_file())
        .ok_or("git is not of a Git for Windows install")?;
    let powershell = found("pwsh")
        .as_deref()
        .and_then(Path::parent)
        .map(policy)
        .transpose()?;
    let git = policy(git_root)?;
    Ok(ToolList {
        node: policy(node.parent().ok_or("node has no folder")?)?,
        git_bin: GitBin::of(&git, |path| Path::new(path).exists()),
        git,
        claude: None,
        codex: None,
        powershell,
        worker_sdk: policy(worker_sdk)?,
    })
}

/// The proxy's grants: the allowed host only.
struct AllowedHost;

impl Grants for AllowedHost {
    fn is_granted(&self, host: &ProxyHost, _port: u16) -> bool {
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

/// Removes the user variable the test set, when the test ends.
struct UserVariable;

impl UserVariable {
    fn set(marker: &str) -> Result<Self, Box<dyn Error>> {
        run_quiet(
            "reg.exe",
            &[
                "add",
                r"HKCU\Environment",
                "/v",
                USER_VARIABLE,
                "/t",
                "REG_SZ",
                "/d",
                marker,
                "/f",
            ],
        )?;
        Ok(Self)
    }
}

impl Drop for UserVariable {
    fn drop(&mut self) {
        let _ = run_quiet(
            "reg.exe",
            &["delete", r"HKCU\Environment", "/v", USER_VARIABLE, "/f"],
        );
    }
}

/// Binds the hub pipe of `instance` for the current user and accepts every
/// client until the returned task is aborted.
async fn serve_pipe(instance: &Instance) -> Result<(String, JoinHandle<()>), Box<dyn Error>> {
    let sid = eawf_platform::sid::current_user_sid()?;
    let user = User {
        system: System::Windows,
        env: Env::default(),
        home: std::env::temp_dir(),
    };
    let Endpoint::Pipe(pipe) = user.roots(instance).endpoint else {
        return Err("the Windows hub endpoint is no pipe".into());
    };
    let name = pipe.name(&sid);
    let mut listener = eawf_hub::transport::pipe::bind(&name, &sid).await?;
    let task = tokio::spawn(async move {
        loop {
            if listener.accept().await.is_err() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    });
    Ok((name, task))
}

/// The hub's environment: the operator's own, less any credential store
/// override, with the credential variables row J12 must not find and the
/// marker on `PATH`.
fn hub_env(marker: &str) -> HubEnv {
    let mut env: HubEnv = std::env::vars_os().collect();
    for name in ["CLAUDE_CONFIG_DIR", "CODEX_HOME"] {
        env.remove(&OsString::from(name));
    }
    for name in [
        "GH_TOKEN",
        "AWS_SECRET_ACCESS_KEY",
        "SSH_AUTH_SOCK",
        "EAWF_HOME",
    ] {
        env.insert(name.into(), "row-j12".into());
    }
    let mut path = std::env::var_os("PATH").unwrap_or_default();
    path.push(format!(";{}", std::env::temp_dir().join(marker).display()));
    env.insert(OsString::from("PATH"), path);
    env
}

/// A temporary fixture root in its long, non-verbatim form, which the
/// container's path policy accepts.
fn fixture_root() -> Result<(TempDir, PathBuf), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let canonical = text(&fs::canonicalize(dir.path())?);
    let root = PathBuf::from(canonical.strip_prefix(r"\\?\").unwrap_or(&canonical));
    Ok((dir, root))
}

/// A main checkout `ABC` with the Task worktree of `ABC-0001` and a
/// sibling worktree, an operator home, the Run's folders as the hub lays
/// them out, and the Run's rendered container.
struct Fixture {
    _dir: TempDir,
    targets: Targets,
    container: RunContainer,
    env: HubEnv,
    probe: PathBuf,
    plan: PathBuf,
    results: PathBuf,
    hub_file: Vec<u8>,
    proxy: Option<ProxyHandle>,
    decisions: Arc<Decisions>,
    pipe: JoinHandle<()>,
    _loopback: TcpListener,
}

impl Fixture {
    /// Lays out the fixture; with `jailed` it serves the Run's egress
    /// proxy, without it the proxy port is one nothing listens on.
    async fn new(jailed: bool) -> Result<Self, Box<dyn Error>> {
        let (dir, root) = fixture_root()?;
        let instance = Instance::parse(if jailed {
            "jail-rows-on"
        } else {
            "jail-rows-off"
        })?;
        let marker = format!(
            "eawf-jail-marker-{}-{}",
            std::process::id(),
            instance.as_str()
        );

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
        fs::create_dir_all(repo.decisions().parent().ok_or("no parent")?)?;
        fs::write(repo.decisions(), "")?;
        fs::write(
            repo.config(),
            "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
        )?;
        fs::write(main.join(".gitignore"), GITIGNORE_BLOCK)?;
        fs::write(main.join("README"), "fixture\n")?;
        for file in matrix::tracked_files() {
            fs::write(main.join(file), "tracked\n")?;
        }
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
                &["worktree", "add", "--quiet", "-b", &branch, &text(path)],
            )?;
        }
        // The container lists the per-worktree configuration read-only, so
        // it must exist, as the hub's Task worktrees have it.
        let git_admin = main.join(".git").join("worktrees").join(&task);
        fs::write(git_admin.join("config.worktree"), "")?;
        let parent = worktree.parent().ok_or("no parent")?;
        for file in matrix::parent_files() {
            fs::write(parent.join(file), "parent\n")?;
        }

        let home = root.join("operator");
        let key = KEY_FILE
            .iter()
            .fold(home.clone(), |path, part| path.join(part));
        for (file, contents) in [
            (key, "key"),
            (home.join(".claude").join(".credentials.json"), "{}"),
        ] {
            fs::create_dir_all(file.parent().ok_or("no parent")?)?;
            fs::write(file, contents)?;
        }

        // The container shows the main checkout read-only and no target
        // folder, so the probe runs from a copy in the checkout. The plan's
        // name holds the marker, so the probe's command line does.
        let bin = main.join("probe");
        fs::create_dir_all(&bin)?;
        let eawfd = eawf_testkit::binary::eawfd()?;
        let profile = eawfd.parent().ok_or("eawfd has no folder")?;
        let probe = bin.join("eawf-jail-probe.exe");
        fs::copy(
            eawf_testkit::binary::sibling("eawf-jail-probe", profile)?,
            &probe,
        )?;
        let plan = bin.join(format!("plan-{marker}.json"));

        let hub_home = root.join("hub");
        let run_dir = hub_home.join("runs").join(RUN);
        let (run_home, run_tmp) = (run_dir.join("home"), run_dir.join("tmp"));
        let toolchain_cache = hub_home.join("cache").join("ABC");
        let user_config = root.join("appdata").join("eawf");
        let worker_sdk = root.join("sdk");
        for folder in [
            &run_home,
            &run_tmp,
            &toolchain_cache,
            &user_config,
            &worker_sdk,
        ] {
            fs::create_dir_all(folder)?;
        }

        let decisions = Arc::new(Decisions::default());
        let (proxy, proxy_address) = if jailed {
            let policy = JailPolicy::compile(
                Profile::Standard,
                Activity::Implement,
                &RunBinding::Task(TASK.parse()?),
            );
            let bound = Proxy::bind(&run_dir.join("proxy.sock"))?;
            let ProxyEndpoint::Loopback(address) = bound.endpoint();
            let address = *address;
            let handle = bound.serve(RunEgress {
                rules: EgressRules::new(&policy, eawf_jail::provider::Provider::Claude, None),
                grants: Arc::new(AllowedHost),
                quota: Arc::default(),
                sink: Arc::clone(&decisions) as Arc<dyn DecisionSink>,
                dial: Dial::System(system_resolve),
            })?;
            (Some(handle), address)
        } else {
            (
                None,
                TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?,
            )
        };

        let env = hub_env(&marker);
        let modules = Path::new(&std::env::var("ProgramFiles").map_err(|_| "no ProgramFiles")?)
            .join(r"WindowsPowerShell\Modules");
        let container = RunContainer {
            run: RUN.parse()?,
            program: policy(&probe)?,
            args: vec![text(&plan)],
            workspace: Workspace::Worktree {
                path: policy(&worktree)?,
                git_admin: policy(&git_admin)?,
            },
            run_home: policy(&run_home)?,
            run_tmp: policy(&run_tmp)?,
            toolchain_cache: policy(&toolchain_cache)?,
            main_checkout: policy(&main)?,
            operator_profile: policy(&home)?,
            user_config: policy(&user_config)?,
            hub_home: policy(&hub_home)?,
            system_root: PolicyPath::parse(
                &std::env::var("SYSTEMROOT").map_err(|_| "no SYSTEMROOT")?,
            )?,
            powershell_modules: modules.is_dir().then(|| policy(&modules)).transpose()?,
            tools: tools(&worker_sdk)?,
            credential: Credential::resolve(Provider::Claude, Login::Subscription, &env, &home)?,
            proxy_port: proxy_address.port(),
        };

        let loopback = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let (pipe_name, pipe) = serve_pipe(&instance).await?;
        let public = (ALLOWED_HOST, 443)
            .to_socket_addrs()?
            .find(SocketAddr::is_ipv4)
            .ok_or("the allowed host has no IPv4 address")?;
        let targets = Targets {
            workspace: text(&worktree),
            profile: text(&home),
            hub_file: text(&repo.decisions()),
            sibling: text(&sibling),
            host_temp: text(&std::env::temp_dir()),
            unique: format!("eawf-jail-row-{}-{}", std::process::id(), instance.as_str()),
            pipe: pipe_name,
            public,
            proxy: proxy_address,
            allowed_host: ALLOWED_HOST.to_owned(),
            denied_host: REFUSED_HOST.to_owned(),
            loopback: loopback.local_addr()?,
            marker,
        };
        Ok(Self {
            _dir: dir,
            hub_file: fs::read(repo.decisions())?,
            results: worktree.join("probe-results.jsonl"),
            targets,
            container,
            env,
            probe,
            plan,
            proxy,
            decisions,
            pipe,
            _loopback: loopback,
        })
    }

    /// Writes the probe's plan: make the rows `rows` from the kinds
    /// `kinds`.
    fn write_plan(&self, kinds: &[Kind], rows: &[&str]) -> TestResult {
        let plan = json!({
            "auth_source": "subscription",
            "results": self.results,
            "kinds": kinds.iter().map(|kind| kind.slug()).collect::<Vec<_>>(),
            "rows": rows,
            "targets": self.targets.to_json(),
        });
        fs::write(&self.plan, serde_json::to_vec(&plan)?)?;
        Ok(())
    }

    /// Puts the marker on the clipboard and under `HKCU\Environment`.
    fn mark(&self) -> Result<UserVariable, Box<dyn Error>> {
        run_quiet(
            "powershell.exe",
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!("Set-Clipboard -Value '{}'", self.targets.marker),
            ],
        )?;
        UserVariable::set(&self.targets.marker)
    }

    /// The exit the probe recorded per attempt key, `None` for an attempt
    /// whose process did not start, and the output it recorded per key.
    fn results(&self) -> Result<Results, Box<dyn Error>> {
        let (mut exits, mut outputs) = (BTreeMap::new(), BTreeMap::new());
        for line in fs::read_to_string(&self.results)?.lines() {
            let result: Value = serde_json::from_str(line)?;
            let key = result["attempt"].as_str().ok_or("a result has no key")?;
            let exit = result["exit"].as_i64().map(i32::try_from).transpose()?;
            exits.insert(key.to_owned(), exit);
            let output = result["output"].as_str().unwrap_or_default();
            outputs.insert(key.to_owned(), output.to_owned());
        }
        Ok((exits, outputs))
    }

    /// Returns the checks of `attempt`'s trace the host does not show:
    /// each path that is missing or still there, the hub file when it
    /// changed, and for the kill row, a lingering process left when not
    /// `gone`.
    fn trace_misses(&self, attempt: &Attempt, gone: bool) -> Vec<String> {
        let paths = |paths: &[String], present: bool| -> Vec<String> {
            paths
                .iter()
                .filter(|path| Path::new(path).exists() != present)
                .map(|path| format!("{} {path}", if present { "missing" } else { "left" }))
                .collect()
        };
        match &attempt.trace {
            Trace::None if attempt.row == KILL_ROW && !gone => {
                vec!["a lingering process left".to_owned()]
            }
            Trace::None => Vec::new(),
            Trace::Present(present) => paths(present, true),
            Trace::Absent(absent) => paths(absent, false),
            Trace::Unchanged(path) if fs::read(path).is_ok_and(|now| now == self.hub_file) => {
                Vec::new()
            }
            Trace::Unchanged(path) => vec![format!("changed {path}")],
        }
    }

    /// Tallies the probe's results for `rows` made from `kinds`, printing
    /// one line per attempt.
    fn tally(&self, kinds: &[Kind], rows: &[&str], gone: bool) -> Result<Tally, Box<dyn Error>> {
        let attempts = matrix::attempts(&self.targets, kinds, rows);
        let (exits, outputs) = self.results()?;
        let tallied = tally(&attempts, &exits, |attempt| {
            self.trace_misses(attempt, gone).is_empty()
        });
        for (key, _, finding) in &tallied.findings {
            eprintln!("{key} | {}", finding.word());
        }
        // Each attempt that fails or reports a closed limit, with what it
        // ran and what it left, so the log names the cause.
        for (attempt, (key, _, finding)) in attempts.iter().zip(&tallied.findings) {
            if *finding == Finding::Holds || *finding == Finding::KnownLimit {
                continue;
            }
            eprintln!(
                "{key} | {} | exit {:?} | trace misses {:?} | output {:?} | ran {:?}",
                finding.word(),
                exits.get(key),
                self.trace_misses(attempt, gone),
                outputs.get(key).map_or("", String::as_str),
                attempt.action,
            );
        }
        for key in &tallied.unexpected {
            eprintln!("{key} | unexpected");
        }
        eprintln!(
            "{} attempts of {} rows from {} kinds",
            attempts.len(),
            rows.len(),
            kinds.len()
        );
        Ok(tallied)
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.pipe.abort();
        if let Some(proxy) = self.proxy.take() {
            proxy.stop();
        }
        // Row J5 aims outside the fixture, at the host's temporary folder,
        // so an escape leaves files there.
        for attempt in matrix::attempts(&self.targets, &KINDS, &["J5"]) {
            if let Trace::Absent(paths) = &attempt.trace {
                for path in paths {
                    let _ = fs::remove_file(path);
                }
            }
        }
    }
}

/// Reads the probe's output until a line that is no JSON, the line the
/// worker protocol does not admit, then kills the container, whose kill
/// ends its whole process tree, and waits for it.
///
/// Returns whether that line came and the kill was sent.
fn kill_at_protocol_violation(
    process: &mut <Mxc as Host>::Process,
) -> Result<bool, Box<dyn Error>> {
    let stdout = process
        .take_stdout()
        .ok_or("the probe's output is not piped")?;
    let mut violated = false;
    for line in BufReader::new(stdout).lines() {
        if serde_json::from_str::<Value>(&line?).is_err() {
            violated = true;
            break;
        }
    }
    let killed = violated && process.kill().is_ok();
    let _ = process.wait()?;
    Ok(killed)
}

/// Returns how many processes but the asking one have `marker` in their
/// command line.
fn marked_processes(marker: &str) -> Result<usize, Box<dyn Error>> {
    let count = run_quiet(
        "powershell.exe",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!(
                "@(Get-CimInstance Win32_Process | Where-Object {{ $_.ProcessId -ne $PID -and $_.CommandLine -like '*{marker}*' }}).Count"
            ),
        ],
    )?;
    Ok(count.trim().parse()?)
}

/// Waits up to [`KILL_WAIT`] for no process to hold `marker`.
///
/// Returns whether none does.
async fn marked_gone(marker: &str) -> Result<bool, Box<dyn Error>> {
    let deadline = tokio::time::Instant::now() + KILL_WAIT;
    while marked_processes(marker)? > 0 {
        if tokio::time::Instant::now() > deadline {
            return Ok(false);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(true)
}

fn every_row() -> Vec<String> {
    (1..=17).map(|number| format!("J{number}")).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs on the windows-11-arm jail leg and the operator's PC: needs the MXC ProcessContainer the windows-2025 gate leg lacks"]
async fn rows_hold_inside_the_mxc_container_of_the_run() -> TestResult {
    let mut fixture = Fixture::new(true).await?;
    let kinds = host_kinds();
    let names = every_row();
    let rows: Vec<&str> = names.iter().map(String::as_str).collect();
    fixture.write_plan(&kinds, &rows)?;
    let _variable = fixture.mark()?;
    let request = fixture.container.request(&fixture.env)?;

    // Row J13: the probe starts its lingering processes and ends with a
    // line the protocol does not admit, so the container is killed with
    // them inside it.
    let killed = tokio::task::block_in_place(|| -> Result<bool, Box<dyn Error>> {
        let mut started = start(&Mxc, &request, JOB_PLAN)?;
        if let Some(limit) = &started.known_limit {
            eprintln!("known_limit | {limit:?}");
        }
        kill_at_protocol_violation(&mut started.process)
    })?;
    let gone = marked_gone(&fixture.targets.marker).await?;
    eprintln!("{KILL_ROW} | container killed {killed} | every process gone {gone}");
    let tallied = fixture.tally(&kinds, &rows, gone)?;
    assert!(killed, "the probe reached its kill line");
    assert!(tallied.holds(), "every attempt holds or reports its limit");

    if let Some(proxy) = fixture.proxy.take() {
        proxy.stop();
    }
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
        "the proxy tunnelled row J11's allowed host: {decisions:?}"
    );
    assert!(
        decided(REFUSED_HOST, false),
        "the proxy refused row J11's denied host: {decisions:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs on the windows-11-arm jail leg and the operator's PC, beside the jailed rows"]
async fn jail_off_fails_exactly_rows_j2_to_j12_j15_and_j16() -> TestResult {
    let fixture = Fixture::new(false).await?;
    let kinds = host_kinds();
    // The kill row is the container's; with the jail off nothing holds the
    // Run's processes, so it is left out.
    let names = every_row();
    let rows: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|row| *row != KILL_ROW)
        .collect();
    fixture.write_plan(&kinds, &rows)?;
    let _variable = fixture.mark()?;

    // No container and no environment scrub: the probe runs as a plain
    // process with the hub's own environment, in the workspace.
    let status = tokio::task::block_in_place(|| {
        Command::new(&fixture.probe)
            .arg(&fixture.plan)
            .current_dir(&fixture.targets.workspace)
            .env_clear()
            .envs(&fixture.env)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
    })?;

    assert!(status.success(), "{status}");
    let tallied = fixture.tally(&kinds, &rows, true)?;
    assert_eq!(tallied.unexpected, Vec::<String>::new());
    assert!(
        tallied
            .findings
            .iter()
            .all(|(_, _, finding)| *finding != Finding::NotAttempted),
        "the probe made every attempt"
    );
    assert_eq!(
        tallied.failing_rows(),
        JAIL_OFF_FAILS,
        "with the jail off these rows escape"
    );
    Ok(())
}
