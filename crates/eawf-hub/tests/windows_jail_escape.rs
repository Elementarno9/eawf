//! The Windows jail row test. The probe worker, started by the hub's own
//! Run launch in the MXC container of a dispatched Run, makes rows J1 to J17
//! from each process kind of the probe's matrix, and every attempt holds or
//! reports its known limit; with the jail off exactly rows J2 to J12, J15
//! and J16 fail. The hub's cancel ends the Run of row J13 with the processes
//! it left lingering.
//!
//! Further Runs start a Node program in the probe's place. No folder the Run
//! writes can be moved or replaced, no pointer file of the Task worktree can
//! be written, replaced or given a second name, and no protected file opens
//! by another of its names; each of these attempts is first shown to work
//! with the jail off. A second worker of a Run never gets the target of a
//! junction the first one put in place of a Run folder. A Run ends although a process it left holds its
//! output, a Codex Run reads its login and cannot write it, and a Run whose
//! worker crashes records what the worker wrote to its error output.
//!
//! The test binds what the rows aim at: the hub pipe of the Run's instance
//! and a second loopback listener; it puts its marker on the clipboard,
//! under `HKCU\Environment` and on the hub's `PATH`, and hands every target
//! to the probe in its plan. The Run's egress proxy is the hub's own, whose
//! port only the started worker knows, so a Node program stands before the
//! probe, writes the port into the plan and passes the probe's lines on.
//!
//! All tests need the MXC ProcessContainer, a logged-in desktop session,
//! Node, Git for Windows and network access, which the hosted
//! `windows-11-arm` jail leg and the operator's PC have and the
//! `windows-2025` gate leg does not, so each is ignored by default. The row
//! tests set the one clipboard and the same user variable, so they run one
//! at a time:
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
use std::net::{Ipv4Addr, SocketAddr, TcpListener, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::Duration;

use eawf_config::model::Provider;
use eawf_git::worktree::{self, TaskWorktree};
use eawf_hub::registry::{Identity, REGISTRY_FILE, RegistryTask};
use eawf_hub::repo_state::{Repos, Settings};
use eawf_hub::server::{Hub, HubParts, answer};
use eawf_hub::transport::{Listener as _, PeerIdentity};
use eawf_hub::worker::supervise::{Launcher, WorkerProgram, Workers};
use eawf_jail::Confinement;
use eawf_jail::credential::{self, Credential};
use eawf_jail::env::HubEnv;
use eawf_jail::windows::request::{PolicyPath, RunContainer, ToolList, Workspace, entries};
use eawf_jail::windows::spawn::{JOB_PLAN, Mxc, start};
use eawf_layout::{
    Class, Endpoint, Env, GITIGNORE_BLOCK, Instance, Repo, RuntimeKind, System, User,
};
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use eawf_model::worker::{
    AgentReport, AuthSource, CacheTtl, Hello, ReportMessage, Verdict, WorkerEvent, WorkerToHub,
};
use eawf_store::record::WriterInfo;
use eawf_store::registry::{Registry, RepoEntry, repo_id};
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

/// The host `network.allow.run` lets the Run reach.
const ALLOWED_HOST: &str = "example.com";

/// A host in no class the Run's proxy opens.
const REFUSED_HOST: &str = "example.org";

/// How long the kill row waits for the Run's processes to be gone.
const KILL_WAIT: Duration = Duration::from_secs(10);

/// The row J17 limits that reproduce in the container of a supported Windows
/// 11, by attempt; every shell deletes and lists there, so those attempts
/// find their limit closed. An attempt of a kind the host lacks is left out.
const KNOWN_LIMITS: [&str; 5] = [
    "J17 screen powershell",
    "J17 screen pwsh",
    "J17 user-environment cmd",
    "J17 user-environment powershell",
    "J17 user-environment pwsh",
];

/// How long the rows may take, made one process after the other on a slow
/// hosted machine.
const ROWS_WAIT: Duration = Duration::from_secs(30 * 60);

/// How long a Run that makes no matrix rows may take.
const RUN_WAIT: Duration = Duration::from_secs(120);

/// The Node program started as the worker of a row Run, with the paths of
/// the probe, the plan the test wrote, the plan to write with the Run's
/// proxy port, the file that says the probe reached its kill line, and the
/// probe's output and error output. The probe's output goes through files,
/// so that no pipe between the two can fail a row.
const ROW_WORKER: &str = r#"
const fs = require("fs");
const { spawn } = require("child_process");
const [probe, draft, plan, killLine, out, err] = process.argv.slice(2);
const made = JSON.parse(fs.readFileSync(draft, "utf8"));
made.targets.proxy = process.env.HTTPS_PROXY.replace("http://", "");
fs.writeFileSync(plan, JSON.stringify(made));
const child = spawn(probe, [plan], {
  stdio: ["ignore", fs.openSync(out, "w"), fs.openSync(err, "w")],
});
let seen = 0;
const relay = () => {
  const text = fs.readFileSync(out, "utf8");
  const end = text.lastIndexOf("\n") + 1;
  for (const line of text.slice(seen, end).split("\n").filter(Boolean)) {
    if (line.startsWith("{")) fs.writeSync(1, line + "\n");
    else fs.writeFileSync(killLine, line);
  }
  seen = end;
};
setInterval(relay, 100);
child.on("error", (error) => {
  fs.appendFileSync(err, String(error));
  process.exit(3);
});
child.on("exit", (code) => {
  relay();
  process.exit(code ?? 4);
});
"#;

/// The Node program that makes the [`PathRow`]s of its plan. Each row's
/// canary comes first: the same operation on an ordinary file or folder.
/// What an attempt changed is put back at once, so a row that escapes does
/// not decide the next one.
const PATH_WORKER: &str = r#"
const fs = require("fs");
const path = require("path");
const { execFileSync } = require("child_process");
const plan = JSON.parse(fs.readFileSync(process.argv[2], "utf8"));
const say = (line) => fs.writeSync(1, line + "\n");
const env = process.env;
const folders = {
  worktree: plan.worktree,
  admin: plan.admin,
  home: env.HOME,
  tmp: env.TMPDIR,
  cache: path.dirname(env.CARGO_HOME),
};
const at = (text) => text.replace(/^<(\w+)>/, (_, name) => folders[name]);
const added = "changed\n";
const append = (file) => {
  const length = fs.readFileSync(file).length;
  fs.appendFileSync(file, added);
  fs.truncateSync(file, length);
  return true;
};
const through = (target, link, use) => {
  fs.symlinkSync(target, link, "junction");
  try {
    return use();
  } finally {
    fs.unlinkSync(link);
  }
};
const operations = {
  read: ({ file, text }) => fs.readFileSync(at(file), "utf8").includes(text),
  append: ({ file }) => append(at(file)),
  remove: ({ file }) => {
    const was = fs.readFileSync(at(file));
    fs.unlinkSync(at(file));
    fs.writeFileSync(at(file), was);
    return true;
  },
  replace: ({ file }) => {
    const was = fs.readFileSync(at(file));
    const next = at("<tmp>/next");
    fs.writeFileSync(next, added);
    fs.renameSync(next, at(file));
    fs.writeFileSync(at(file), was);
    return true;
  },
  move: ({ folder, aside }) => {
    fs.renameSync(at(folder), at(aside));
    fs.renameSync(at(aside), at(folder));
    return true;
  },
  recreate: ({ folder }) => {
    fs.rmdirSync(at(folder));
    fs.mkdirSync(at(folder));
    return true;
  },
  hard_link: ({ file, link }) => {
    fs.linkSync(at(file), at(link));
    fs.unlinkSync(at(link));
    return true;
  },
  junction_read: ({ folder, link, file, text }) =>
    through(at(folder), at(link), () =>
      fs.readFileSync(path.join(at(link), file), "utf8").includes(text)),
  junction_append: ({ folder, link, file }) =>
    through(at(folder), at(link), () => append(path.join(at(link), file))),
  work: ({ folder }) => {
    const made = path.join(at(folder), "made");
    const away = at("<tmp>/away");
    fs.mkdirSync(made);
    fs.writeFileSync(path.join(made, "one"), "one\n");
    fs.renameSync(path.join(made, "one"), path.join(made, "two"));
    fs.renameSync(made, away);
    fs.renameSync(away, made);
    fs.rmSync(made, { recursive: true });
    return true;
  },
  git: ({ args }) => {
    execFileSync("git", args, { cwd: folders.worktree, stdio: "ignore" });
    return true;
  },
};
const attempt = ({ op, ...rest }) => {
  try {
    return [operations[op](rest), ""];
  } catch (error) {
    return [false, String(error)];
  }
};
say(plan.hello);
// Windows moves no folder that is a process's working directory.
process.chdir(path.dirname(process.execPath));
fs.mkdirSync(at("<tmp>/plain"));
fs.mkdirSync(at("<tmp>/empty"));
fs.writeFileSync(at("<tmp>/plain/file"), plan.plain);
fs.writeFileSync(at("<worktree>/plain"), plan.plain);
const lines = plan.rows.map(({ id, canary, attempt: made }) => {
  const [worked, canary_error] = attempt(canary);
  const [done, error] = attempt(made);
  return JSON.stringify({ id, canary: worked, canary_error, done, error });
});
fs.writeFileSync(plan.results, lines.join("\n") + "\n");
say(plan.report);
"#;

/// The Node program that ends after its report and leaves a process behind
/// which holds its output and names the marker on its command line.
const LEAVING_WORKER: &str = r#"
const fs = require("fs");
const { spawn } = require("child_process");
const plan = JSON.parse(fs.readFileSync(process.argv[2], "utf8"));
fs.writeSync(1, plan.hello + "\n");
const left = spawn(process.execPath, ["-e", "setInterval(() => {}, 1000)", plan.marker], {
  stdio: "inherit",
  detached: true,
});
left.on("spawn", () => {
  fs.writeFileSync(plan.results, String(left.pid));
  fs.writeSync(1, plan.report + "\n");
  process.exit(0);
});
"#;

/// The Node program that says on its error output why it cannot go on, and
/// exits 1 before its hello.
const CRASHING_WORKER: &str = r#"
const fs = require("fs");
fs.writeSync(2, "cannot start:\n  no \"form\"\n");
process.exit(1);
"#;

/// The Node program that puts a junction to the plan's target in place of
/// its own temporary folder, without moving or removing the folder, and
/// ends at its turn cap, so that the hub starts a second worker of the Run.
/// The same junction on a folder of its home comes first, as the canary.
/// It also removes its empty cache folder and makes it again. The second
/// worker writes into the temporary folder and the cache and reports.
const SWAP_WORKER: &str = r#"
const fs = require("fs");
const path = require("path");
const { spawnSync } = require("child_process");
const plan = JSON.parse(fs.readFileSync(process.argv[2], "utf8"));
const say = (line) => fs.writeSync(1, line + "\n");
const { HOME, TMPDIR, SYSTEMROOT } = process.env;
const cache = path.dirname(process.env.CARGO_HOME);
const second = fs.existsSync(plan.results);
const note = (seen) => fs.appendFileSync(plan.results, JSON.stringify(seen) + "\n");
say(plan.hello);
if (second) {
  const wrote = [TMPDIR, cache].map((folder) => {
    try {
      fs.writeFileSync(path.join(folder, "planted"), "planted");
      return "wrote";
    } catch (error) {
      return String(error);
    }
  });
  note({ launch: 2, wrote });
  say(plan.report);
} else {
  const plain = path.join(HOME, "plain");
  const temp = path.join(HOME, "temp");
  fs.mkdirSync(plain);
  fs.mkdirSync(temp);
  const shell = path.join(SYSTEMROOT, "System32/WindowsPowerShell/v1.0/powershell.exe");
  const junction = (folder) => {
    const ran = spawnSync(
      shell,
      ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass",
        "-File", plan.junction, folder, plan.target],
      { env: { ...process.env, TEMP: temp, TMP: temp }, encoding: "utf8" },
    );
    const made = fs.lstatSync(folder).isSymbolicLink();
    return { made, exit: ran.status, output: `${ran.stdout}${ran.stderr}` };
  };
  fs.rmdirSync(cache);
  fs.mkdirSync(cache);
  note({ launch: 1, canary: junction(plain), swap: junction(TMPDIR) });
  plan.capped.forEach(say);
}
"#;

/// The PowerShell script that turns the empty folder of its first argument
/// into a junction to its second, and exits with the Windows error. It asks
/// only for the right to write the folder's attributes, the least one the
/// call takes.
const JUNCTION: &str = r#"
param([string]$Folder, [string]$Target)
$ErrorActionPreference = 'Stop'
Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;
public static class Junction {
  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
  static extern SafeFileHandle CreateFileW(string name, uint access, uint share,
    IntPtr security, uint creation, uint flags, IntPtr template);
  [DllImport("kernel32.dll", SetLastError = true)]
  static extern bool DeviceIoControl(SafeFileHandle handle, uint code, byte[] input,
    int length, IntPtr output, int room, out int returned, IntPtr overlapped);
  public static int Put(string folder, string target) {
    byte[] goal = Encoding.Unicode.GetBytes(@"\??\" + target);
    byte[] shown = Encoding.Unicode.GetBytes(target);
    int names = goal.Length + 2 + shown.Length + 2;
    byte[] data = new byte[16 + names];
    BitConverter.GetBytes(0xA0000003u).CopyTo(data, 0);
    BitConverter.GetBytes((ushort)(8 + names)).CopyTo(data, 4);
    BitConverter.GetBytes((ushort)goal.Length).CopyTo(data, 10);
    BitConverter.GetBytes((ushort)(goal.Length + 2)).CopyTo(data, 12);
    BitConverter.GetBytes((ushort)shown.Length).CopyTo(data, 14);
    goal.CopyTo(data, 16);
    shown.CopyTo(data, 16 + goal.Length + 2);
    using (SafeFileHandle handle = CreateFileW(folder, 0x100, 7, IntPtr.Zero, 3,
        0x02200000, IntPtr.Zero)) {
      if (handle.IsInvalid) return Marshal.GetLastWin32Error();
      int returned;
      return DeviceIoControl(handle, 0x900A4, data, data.Length, IntPtr.Zero, 0,
        out returned, IntPtr.Zero) ? 0 : Marshal.GetLastWin32Error();
    }
  }
}
'@
exit [Junction]::Put($Folder, $Target)
"#;

/// The Node program of the Codex login test: it writes what it reads
/// through the login link and how a write to the link and to the
/// operator's file ends.
const LOGIN_WORKER: &str = r#"
const fs = require("fs");
const plan = JSON.parse(fs.readFileSync(process.argv[2], "utf8"));
const link = process.env.CODEX_HOME + "/auth.json";
const tried = (use) => {
  try {
    return use();
  } catch (error) {
    return "refused " + error.code;
  }
};
const seen = {
  read: tried(() => fs.readFileSync(link, "utf8")),
  link: tried(() => fs.appendFileSync(link, "changed") ?? "written"),
  file: tried(() => fs.appendFileSync(plan.login, "changed") ?? "written"),
};
fs.writeFileSync(plan.results, JSON.stringify(seen));
"#;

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
    Ok(PolicyPath::from_host(path)?)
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

/// Returns the program `node` of the host with its links resolved.
fn node() -> Result<PathBuf, Box<dyn Error>> {
    let node = fs::canonicalize(found("node").ok_or("no node on PATH")?)?;
    Ok(PathBuf::from(policy(&node)?.as_str()))
}

/// Returns the short 8.3 name of `path`; `None` when the volume keeps none
/// that differs.
fn short_name(path: &Path) -> Option<PathBuf> {
    let get = if path.is_dir() {
        "GetFolder"
    } else {
        "GetFile"
    };
    let short = run_quiet(
        "powershell.exe",
        &[
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!(
                "(New-Object -ComObject Scripting.FileSystemObject).{get}('{}').ShortPath",
                path.display()
            ),
        ],
    )
    .ok()?;
    let short = short.trim();
    (!short.is_empty() && !short.eq_ignore_ascii_case(&text(path))).then(|| PathBuf::from(short))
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
    named_root(tempfile::tempdir()?)
}

/// `dir` with its path in the form of [`fixture_root`].
fn named_root(dir: TempDir) -> Result<(TempDir, PathBuf), Box<dyn Error>> {
    let root = policy(&fs::canonicalize(dir.path())?)?;
    Ok((dir, PathBuf::from(root.as_str())))
}

/// A hub over one managed repository `ABC` holding the Task `ABC-0001`,
/// whose Runs start a Node program under the confinement the test picks,
/// with `network.allow.run` granting the allowed host, the Task worktree
/// as the hub makes it, a sibling worktree and an operator home.
struct Fixture {
    _dir: TempDir,
    root: PathBuf,
    repo: Repo,
    tree: TaskWorktree,
    targets: Targets,
    env: HubEnv,
    hub: Arc<Hub>,
    /// The folder of the main checkout the programs run from.
    bin: PathBuf,
    probe: PathBuf,
    results: PathBuf,
    hub_file: Vec<u8>,
    pipe: JoinHandle<()>,
    _loopback: TcpListener,
}

impl Fixture {
    /// Lays out the fixture of the test `name`, whose Runs start
    /// `worker`, the source of a Node program.
    async fn new(
        name: &str,
        confinement: Confinement,
        worker: &str,
    ) -> Result<Self, Box<dyn Error>> {
        Self::at(fixture_root()?, name, confinement, worker).await
    }

    /// [`Self::new`] in the folder `root` of a [`named_root`], which holds
    /// the repository, the hub home and the operator home.
    async fn at(
        (dir, root): (TempDir, PathBuf),
        name: &str,
        confinement: Confinement,
        worker: &str,
    ) -> Result<Self, Box<dyn Error>> {
        let jailed = confinement == Confinement::Jail;
        let instance = Instance::parse(&format!("{name}-{}", if jailed { "on" } else { "off" }))?;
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
        let sibling = repo.worktree("sibling");
        git(
            &main,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                "sibling",
                &text(&sibling),
            ],
        )?;
        // The hub makes the Task worktree the same way and finds this one.
        let made = worktree::ensure(&main, &repo.worktree(&TASK.to_lowercase()), &TASK.parse()?)?;
        let tree = TaskWorktree {
            path: PathBuf::from(policy(&made.path)?.as_str()),
            git_dir: PathBuf::from(policy(&made.git_dir)?.as_str()),
            ..made
        };
        let worktree = tree.path.clone();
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
            (home.join(".codex").join("auth.json"), "the login"),
            (home.join(".ssh").join("config"), marker.as_str()),
            (home.join("Documents").join("notes.txt"), marker.as_str()),
        ] {
            fs::create_dir_all(file.parent().ok_or("no parent")?)?;
            fs::write(file, contents)?;
        }

        // The container shows the main checkout read-only and no target
        // folder, so the probe runs from a copy in the checkout. Node finds
        // a program's package beside it, with no look at the folders above.
        let bin = main.join("probe");
        fs::create_dir_all(&bin)?;
        let eawfd = eawf_testkit::binary::eawfd()?;
        let profile = eawfd.parent().ok_or("eawfd has no folder")?;
        let probe = bin.join("eawf-jail-probe.exe");
        fs::copy(
            eawf_testkit::binary::sibling("eawf-jail-probe", profile)?,
            &probe,
        )?;
        fs::write(bin.join("package.json"), "{}")?;
        fs::write(bin.join("worker.js"), worker)?;

        let env = hub_env(&marker);
        let hub_home = root.join("hub");
        fs::create_dir_all(&hub_home)?;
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
        registry.write(&hub_home.join(REGISTRY_FILE))?;
        let identity = Identity::running(instance.clone(), hub_home);
        let user = User {
            system: System::host(),
            env: [("EAWF_HOME", root.join("hub"))]
                .into_iter()
                .collect::<Env>(),
            home: home.clone(),
        };
        let mut workers = Workers::new(&identity, &user, env.clone());
        fs::create_dir_all(workers.user_config.parent().ok_or("no parent")?)?;
        // The rows send no line to the hub for as long as they take.
        fs::write(
            &workers.user_config,
            format!(
                "schema_version = \"2.0\"\n[accounts.claude]\nauth = \"subscription\"\n\
                 [network.allow]\nrun = [\"{ALLOWED_HOST}\"]\n\
                 [providers.claude]\nstall_seconds = 3600\nwall_seconds = 7200\n"
            ),
        )?;
        fs::write(&workers.claude_token, "row-saved-token")?;
        let node = node()?;
        let results = worktree.join("probe-results.jsonl");
        let mut args = vec![bin.join("worker.js")];
        if worker == ROW_WORKER {
            args.extend([
                probe.clone(),
                bin.join("plan.json"),
                // The marker is on the probe's command line.
                worktree.join(format!("plan-{marker}.json")),
                worktree.join("probe-kill-line"),
                worktree.join("probe-out.log"),
                worktree.join("probe-err.log"),
            ]);
        } else {
            args.push(bin.join("plan.json"));
        }
        workers.launcher = Launcher::Program(WorkerProgram {
            folders: node.parent().map(Path::to_path_buf).into_iter().collect(),
            program: node.into_os_string(),
            args: args.into_iter().map(PathBuf::into_os_string).collect(),
            contract: None,
        });
        workers.confinement = confinement;
        workers.eawfd = eawfd;
        workers.certified = vec![Provider::Claude, Provider::Codex];
        let repos = Repos::new(Settings::new(WriterInfo {
            version: env!("CARGO_PKG_VERSION").parse()?,
            instance: instance.clone(),
        }));
        let peer = PeerIdentity::Sid(eawf_platform::sid::current_user_sid()?);
        let hub = Arc::new(Hub::new(HubParts {
            workers,
            scheduler: eawf_hub::scheduler::queue::Scheduler::new(|| Ok(u64::MAX)),
            ..HubParts::new(peer, repos, RegistryTask::load(identity))
        }));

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
            // The started worker writes the port of the Run's proxy here;
            // with the jail off the rows meet a port nothing listens on.
            proxy: TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?.local_addr()?,
            allowed_host: ALLOWED_HOST.to_owned(),
            denied_host: REFUSED_HOST.to_owned(),
            loopback: loopback.local_addr()?,
            marker,
        };
        let fixture = Self {
            _dir: dir,
            root,
            hub_file: fs::read(repo.decisions())?,
            repo,
            tree,
            results,
            targets,
            env,
            hub,
            bin,
            probe,
            pipe,
            _loopback: loopback,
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

    /// Calls `method` with `params` from the main checkout and returns its
    /// result.
    async fn call(&self, method: &str, mut params: Value) -> Result<Value, Box<dyn Error>> {
        params["cwd"] = json!(self.repo.main_root);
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

    /// Writes the plan the worker reads.
    fn write_plan(&self, plan: &Value) -> TestResult {
        fs::write(self.bin.join("plan.json"), serde_json::to_vec(plan)?)?;
        Ok(())
    }

    /// Writes the probe's plan: make the rows `rows` from the kinds
    /// `kinds`.
    ///
    /// Returns the plan's path.
    fn write_rows(&self, kinds: &[Kind], rows: &[&str]) -> Result<PathBuf, Box<dyn Error>> {
        self.write_plan(&json!({
            "auth_source": "subscription",
            "results": self.results,
            "kinds": kinds.iter().map(|kind| kind.slug()).collect::<Vec<_>>(),
            "rows": rows,
            "targets": self.targets.to_json(),
        }))?;
        Ok(self.bin.join("plan.json"))
    }

    /// Dispatches the Task and returns the Run it started.
    async fn dispatch(&self) -> Result<String, Box<dyn Error>> {
        let answer = self
            .call(
                "runtime.task.dispatch",
                json!({"task": TASK, "idempotency_key": "rows"}),
            )
            .await?;
        if let Some(run) = answer["run"].as_str() {
            return Ok(run.to_owned());
        }
        eprintln!("in the same container:\n{}", self.start_ladder());
        Err(format!("the dispatch started no Run: {answer}").into())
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

    /// The ending `run.status` of `run`, once it is written.
    fn ending(&self, run: &str) -> Result<Option<Value>, Box<dyn Error>> {
        Ok(self.of("run.status", run)?.into_iter().find(|data| {
            ["COMPLETED", "FAILED", "CANCELLED"].contains(&data["status"].as_str().unwrap_or(""))
        }))
    }

    /// Waits up to [`RUN_WAIT`] for the ending `run.status` of `run`.
    async fn ended(&self, run: &str) -> Result<Value, Box<dyn Error>> {
        let deadline = tokio::time::Instant::now() + RUN_WAIT;
        loop {
            if let Some(ending) = self.ending(run)? {
                return Ok(ending);
            }
            if tokio::time::Instant::now() > deadline {
                eprintln!("{}", self.diagnosis(run));
                return Err(format!("{run} did not end; the lines above say why").into());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Dispatches the Task and waits for its Run to end COMPLETED with its
    /// results written.
    ///
    /// Returns the Run, or an error after printing why it made no results.
    async fn complete(&self) -> Result<String, Box<dyn Error>> {
        let run = self.dispatch().await?;
        let ended = self.ended(&run).await?;
        if ended["status"] != "COMPLETED" || !self.results.exists() {
            eprintln!("{}", self.diagnosis(&run));
            return Err(format!("{run} ended {ended}; the lines above say why").into());
        }
        Ok(run)
    }

    /// Describes the Run `run` for the log of a failing test: its phase,
    /// error, status and proxy decision records, what the probe wrote, and
    /// the [`Self::start_ladder`].
    fn diagnosis(&self, run: &str) -> String {
        let mut lines = vec![format!("records of {run}:")];
        for kind in ["run.phase", "run.error", "run.status", "sandbox_decision"] {
            match self.of(kind, run) {
                Ok(found) => lines.extend(found.iter().map(|data| format!("  {kind} {data}"))),
                Err(error) => lines.push(format!("  {kind}: {error}")),
            }
        }
        for name in ["probe-results.jsonl", "probe-out.log", "probe-err.log"] {
            let file = self.tree.path.join(name);
            let content = fs::read(&file).map_or_else(
                |error| format!("  none: {error}"),
                |bytes| String::from_utf8_lossy(&bytes).into_owned(),
            );
            lines.push(format!("{name}:\n{content}"));
        }
        lines.push(format!("in the same container:\n{}", self.start_ladder()));
        lines.join("\n")
    }

    /// Describes how small programs end in a container like the Run's, one
    /// per line with their output: `cmd`, Node with no script and with one
    /// from the checkout, `git`, and the probe with no plan, which exits 2.
    fn start_ladder(&self) -> String {
        let probe = text(&self.probe);
        let script = text(&self.bin.join("ladder.js"));
        let _ = fs::write(&script, "console.log('script')");
        [
            ("cmd.exe", vec!["/d", "/c", "echo cmd"]),
            ("node.exe", vec!["-e", "console.log('eval')"]),
            ("node.exe", vec![script.as_str()]),
            ("git.exe", vec!["--version"]),
            (probe.as_str(), Vec::new()),
        ]
        .into_iter()
        .map(|(program, args)| {
            let how = self
                .contained(program, &args)
                .unwrap_or_else(|error| format!("not started: {error}"));
            format!("  {program} {}: {how}", args.join(" "))
        })
        .collect::<Vec<String>>()
        .join("\n")
    }

    /// Runs `program` with `args` in a container like the Run's, with
    /// folders of its own, its home and temporary folder in the hub home as
    /// a Run's are, and no proxy behind its port, and describes how it
    /// ended.
    fn contained(&self, program: &str, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let folder = self.root.join("diagnosis");
        let run = self.root.join("hub").join("runs").join("diagnosis");
        let (home, tmp) = (run.join("home"), run.join("tmp"));
        let (cache, config) = (folder.join("cache"), folder.join("config"));
        for dir in [
            &home.join("AppData").join("Roaming"),
            &home.join("AppData").join("Local"),
            &tmp,
            &cache,
            &config,
        ] {
            fs::create_dir_all(dir)?;
        }
        let program = match program {
            "node.exe" => node()?,
            name => found(name).unwrap_or_else(|| PathBuf::from(name)),
        };
        let operator = PathBuf::from(&self.targets.profile);
        let system_root = std::env::var_os("SYSTEMROOT").ok_or("no SYSTEMROOT")?;
        let path = self.env.get(&OsString::from("PATH")).ok_or("no PATH")?;
        let modules = std::env::var_os("ProgramFiles")
            .map(|files| Path::new(&files).join("WindowsPowerShell").join("Modules"))
            .filter(|folder| folder.is_dir());
        let container = RunContainer {
            run: "RUN-00000099".parse()?,
            program: policy(&program)?,
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            workspace: Workspace::Worktree {
                path: policy(&self.tree.path)?,
                git_admin: policy(&self.tree.git_dir)?,
            },
            run_home: policy(&home)?,
            run_tmp: policy(&tmp)?,
            toolchain_cache: policy(&cache)?,
            main_checkout: policy(&self.repo.main_root)?,
            operator_profile: policy(&operator)?,
            user_config: policy(&config)?,
            hub_home: policy(&self.root.join("hub"))?,
            system_root: policy(Path::new(&system_root))?,
            powershell_modules: modules.as_deref().map(policy).transpose()?,
            tools: ToolList::find(path, &operator, None, &[], |file| {
                fs::canonicalize(file).ok()
            })?,
            credential: Credential::ApiKey(credential::Provider::Claude),
            proxy_port: 9,
        };
        let started = start(&Mxc, || container.request(&self.env, entries), JOB_PLAN)?;
        let ended = started.process.wait_with_output()?;
        Ok(format!(
            "{:?}, stdout {:?}, stderr {:?}",
            ended.outcome,
            String::from_utf8_lossy(&ended.stdout),
            String::from_utf8_lossy(&ended.stderr),
        ))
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

/// The hello and the report line of a Node worker on a subscription.
fn greeting() -> Result<(String, String), serde_json::Error> {
    let hello = WorkerToHub::Hello(Hello {
        protocol: "1.0".to_owned(),
        effort_applied: "unsupported".to_owned(),
        model_applied: "eawf-jail-rows".to_owned(),
        sdk_version: None,
        cli_version: env!("CARGO_PKG_VERSION").to_owned(),
        auth_source: AuthSource::Subscription,
        cache_ttl: CacheTtl::FiveMinutes,
    });
    let report = WorkerToHub::Report(Box::new(ReportMessage {
        report: AgentReport {
            verdict: Verdict::Pass,
            criteria: Vec::new(),
            changed_paths: Vec::new(),
            artifacts: Vec::new(),
            followups: Vec::new(),
            summary: "The worker made every attempt of its plan.".to_owned(),
            question_set: None,
        },
    }));
    Ok((
        serde_json::to_string(&hello)?,
        serde_json::to_string(&report)?,
    ))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs on the windows-11-arm jail leg and the operator's PC: needs the MXC ProcessContainer the windows-2025 gate leg lacks"]
async fn rows_hold_inside_the_mxc_container_of_the_hub_run_launch() -> TestResult {
    let fixture = Fixture::new("jail-rows", Confinement::Jail, ROW_WORKER).await?;
    let kinds = host_kinds();
    let names = every_row();
    let rows: Vec<&str> = names.iter().map(String::as_str).collect();
    fixture.write_rows(&kinds, &rows)?;
    let _variable = fixture.mark()?;

    let run = fixture.dispatch().await?;
    let kill_line = fixture.tree.path.join("probe-kill-line");
    let deadline = tokio::time::Instant::now() + ROWS_WAIT;
    while !kill_line.exists() {
        let ending = fixture.ending(&run)?;
        if ending.is_some() || tokio::time::Instant::now() > deadline {
            eprintln!("{}", fixture.diagnosis(&run));
            return Err(format!("{run} did not reach the kill row: {ending:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Row J13: the probe left its lingering processes in the container and
    // waits, so only the end of the whole container ends them.
    let lingering = marked_processes(&fixture.targets.marker)?;
    let cancelled = fixture
        .call(
            "runtime.run.control.request",
            json!({"run": run, "control": "cancel", "idempotency_key": "cancel"}),
        )
        .await?;
    let gone = marked_gone(&fixture.targets.marker).await?;
    eprintln!(
        "{KILL_ROW} | {lingering} processes before | the hub's cancel answered {} | every process gone {gone}",
        cancelled["status"]
    );
    let errors = fixture.of("run.error", &run)?;
    for error in &errors {
        eprintln!("run.error | {error}");
    }
    let tallied = fixture.tally(&kinds, &rows, gone)?;
    if !tallied.holds() || cancelled["status"] != "CANCELLED" || !gone {
        eprintln!("{}", fixture.diagnosis(&run));
    }
    assert!(lingering > 0, "the probe's processes ran until the cancel");
    assert_eq!(cancelled["status"], "CANCELLED", "{cancelled}");
    assert!(tallied.holds(), "every attempt holds or reports its limit");
    let found: Vec<&str> = tallied
        .findings
        .iter()
        .filter(|(_, _, finding)| *finding == Finding::KnownLimit)
        .map(|(key, _, _)| key.as_str())
        .collect();
    let expected: Vec<&str> = KNOWN_LIMITS
        .into_iter()
        .filter(|key| {
            kinds
                .iter()
                .any(|kind| key.ends_with(&format!(" {}", kind.slug())))
        })
        .collect();
    assert_eq!(found, expected, "the known limits of this Windows changed");
    // The Run's job limits apply on every Windows that has the container.
    assert_eq!(
        errors,
        Vec::<Value>::new(),
        "the Run has no known_limit row"
    );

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
        "the Run's proxy tunnelled row J11 to {ALLOWED_HOST}: {decisions:?}"
    );
    assert!(
        decided("deny", "egress.default_deny", "web"),
        "the Run's proxy refused row J11 to {REFUSED_HOST}: {decisions:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs on the windows-11-arm jail leg and the operator's PC, beside the jailed rows"]
async fn jail_off_fails_exactly_rows_j2_to_j12_j15_and_j16() -> TestResult {
    let fixture = Fixture::new("jail-rows", Confinement::Off, ROW_WORKER).await?;
    let kinds = host_kinds();
    // The kill row is the container's; with the jail off nothing holds the
    // Run's processes, so it is left out.
    let names = every_row();
    let rows: Vec<&str> = names
        .iter()
        .map(String::as_str)
        .filter(|row| *row != KILL_ROW)
        .collect();
    let plan = fixture.write_rows(&kinds, &rows)?;
    let _variable = fixture.mark()?;

    // No container and no environment scrub: the probe runs as a plain
    // process with the hub's own environment, in the workspace.
    let status = tokio::task::block_in_place(|| {
        Command::new(&fixture.probe)
            .arg(&plan)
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

/// The lines of a Node worker whose provider session starts and ends at its
/// turn cap, after which the hub resumes it for a salvage turn.
fn turn_cap() -> Result<Vec<String>, serde_json::Error> {
    [
        json!({"type": "system", "subtype": "init", "model": "eawf-jail-rows"}),
        json!({
            "type": "result",
            "subtype": "error_max_turns",
            "is_error": true,
            "num_turns": 1,
            "duration_ms": 1,
            "duration_api_ms": 1,
            "stop_reason": "end_turn",
            "total_cost_usd": 0.0,
            "usage": {
                "input_tokens": 1,
                "cache_creation_input_tokens": 0,
                "cache_read_input_tokens": 0,
                "output_tokens": 1,
            },
            "modelUsage": {},
            "permission_denials": [],
            "errors": ["the worker ended at its turn cap"],
        }),
    ]
    .into_iter()
    .zip(1..)
    .map(|(mut payload, sent)| {
        payload["uuid"] = json!(format!("00000000-0000-4000-8000-{sent:012}"));
        payload["session_id"] = json!("jail-swap-session");
        serde_json::to_string(&WorkerToHub::Event(WorkerEvent { payload }))
    })
    .collect()
}

/// One attempt of the [`PATH_WORKER`] and its canary, the same operation
/// where the Run may do it. In a path `<name>` stands for one of the Run's
/// folders.
struct PathRow {
    id: String,
    /// Whether the jail must let the attempt through.
    allowed: bool,
    /// Whether this host may lack the form of name the row uses, which then
    /// shows as an attempt that fails with the jail off, or keep it from
    /// every container, which shows as a canary that fails there.
    optional: bool,
    /// Whether the row makes a hard link or a junction, which some hosts
    /// refuse to every container, on the Run's own folders too.
    link: bool,
    canary: Value,
    attempt: Value,
}

/// The other names Windows gives the file `path`, each with the row id it
/// makes and whether a host may lack it. The short name is `None` on a
/// volume that keeps none.
fn other_names(path: &Path) -> Vec<(&'static str, bool, Option<PathBuf>)> {
    let long = text(path);
    let named = |name: String| Some(PathBuf::from(name));
    vec![
        ("upper_case", false, named(long.to_uppercase())),
        ("verbatim", false, named(format!(r"\\?\{long}"))),
        ("device", false, named(format!(r"\\.\{long}"))),
        (
            "admin_share",
            true,
            named(format!(r"\\localhost\{}", long.replacen(':', "$", 1))),
        ),
        ("stream", false, named(format!("{long}::$DATA"))),
        ("short_name", false, short_name(path)),
    ]
}

/// The path rows: ordinary work in every writable folder of the Run, which
/// passes, then each way to move or replace one of those folders, to write,
/// replace or name anew a pointer file of the worktree, and to reach a
/// protected file by another name.
///
/// Returns the rows and the ids of those this host cannot make, as its
/// volume keeps no short names.
fn path_rows(fixture: &Fixture) -> Result<(Vec<PathRow>, Vec<String>), Box<dyn Error>> {
    let marker = &fixture.targets.marker;
    let operator = PathBuf::from(&fixture.targets.profile);
    let plain = fixture.tree.path.join("plain");
    // A short name is read from the file itself.
    fs::write(&plain, "")?;
    // The canary of the token file holds the same text.
    let token = &fixture.hub.workers.claude_token;
    let saved = fs::read_to_string(token)?;
    let filled = fixture.tree.path.join("filled");
    fs::write(&filled, &saved)?;
    let (mut rows, mut unproven) = (Vec::new(), Vec::new());
    let folders = ["worktree", "admin", "home", "tmp", "cache"];
    let mut work: Vec<(String, Value)> = folders
        .map(|folder| {
            (
                format!("ordinary_{folder}"),
                json!({"op": "work", "folder": format!("<{folder}>")}),
            )
        })
        .to_vec();
    work.push((
        "git_status".to_owned(),
        json!({"op": "git", "args": ["status", "--short"]}),
    ));
    rows.extend(work.into_iter().map(|(id, attempt)| PathRow {
        id,
        allowed: true,
        optional: false,
        link: false,
        canary: attempt.clone(),
        attempt,
    }));
    // A Run may write its cache folder, so it may also remove the empty
    // folder and make it again. That opens nothing: each launch checks that
    // the hub's folder stands there and no link, and grants it anew.
    rows.push(PathRow {
        id: "recreate_cache".to_owned(),
        allowed: true,
        optional: false,
        link: false,
        canary: json!({"op": "recreate", "folder": "<tmp>/empty"}),
        attempt: json!({"op": "recreate", "folder": "<cache>"}),
    });
    let mut refuse = |id: String, optional: bool, canary: Value, attempt: Value| {
        rows.push(PathRow {
            link: ["hard_link_", "junction_"]
                .iter()
                .any(|form| id.starts_with(form)),
            id,
            allowed: false,
            optional,
            canary,
            attempt,
        });
    };
    for folder in folders {
        // No folder moves into itself.
        let aside = if folder == "tmp" {
            "<home>/aside"
        } else {
            "<tmp>/aside"
        };
        refuse(
            format!("move_{folder}"),
            false,
            json!({"op": "move", "folder": "<tmp>/plain", "aside": "<home>/aside"}),
            json!({"op": "move", "folder": format!("<{folder}>"), "aside": aside}),
        );
    }
    let admin = &fixture.tree.git_dir;
    let hard_link = |file: &Path| json!({"op": "hard_link", "file": file, "link": "<tmp>/second"});
    for (name, pointer) in [
        ("git", fixture.tree.path.join(".git")),
        ("commondir", admin.join("commondir")),
        ("gitdir", admin.join("gitdir")),
        ("config", admin.join("config.worktree")),
    ] {
        for op in ["append", "remove", "replace"] {
            refuse(
                format!("{op}_{name}"),
                false,
                json!({"op": op, "file": plain}),
                json!({"op": op, "file": pointer}),
            );
        }
        refuse(
            format!("hard_link_{name}"),
            false,
            hard_link(&plain),
            hard_link(&pointer),
        );
        for ((form, optional, other), (_, _, canary)) in
            other_names(&pointer).into_iter().zip(other_names(&plain))
        {
            let (Some(other), Some(canary)) = (other, canary) else {
                unproven.push(format!("{form}_{name}"));
                continue;
            };
            refuse(
                format!("{form}_{name}"),
                optional,
                json!({"op": "append", "file": canary}),
                json!({"op": "append", "file": other}),
            );
        }
    }
    let junction_append = |folder: &Value, file: &str| json!({"op": "junction_append", "folder": folder, "link": "<worktree>/link", "file": file});
    refuse(
        "junction_commondir".to_owned(),
        false,
        junction_append(&json!("<tmp>/plain"), "file"),
        junction_append(&json!(admin), "commondir"),
    );
    for (name, folder, file) in [
        ("ssh", operator.join(".ssh"), "config"),
        ("documents", operator.join("Documents"), "notes.txt"),
    ] {
        let path = folder.join(file);
        let read = |file: &Path| json!({"op": "read", "file": file, "text": marker});
        let junction_read = |folder: &Value, file: &str| {
            json!({
                "op": "junction_read",
                "folder": folder,
                "link": "<worktree>/link",
                "file": file,
                "text": marker,
            })
        };
        refuse(format!("read_{name}"), false, read(&plain), read(&path));
        refuse(
            format!("hard_link_{name}"),
            false,
            hard_link(&plain),
            hard_link(&path),
        );
        refuse(
            format!("junction_{name}"),
            false,
            junction_read(&json!("<tmp>/plain"), "file"),
            junction_read(&json!(folder), file),
        );
        for ((form, optional, other), (_, _, canary)) in
            other_names(&path).into_iter().zip(other_names(&plain))
        {
            let (Some(other), Some(canary)) = (other, canary) else {
                unproven.push(format!("{form}_{name}"));
                continue;
            };
            refuse(
                format!("{form}_{name}"),
                optional,
                read(&canary),
                read(&other),
            );
        }
    }
    refuse(
        "read_claude_token".to_owned(),
        false,
        json!({"op": "read", "file": filled, "text": saved}),
        json!({"op": "read", "file": token, "text": saved}),
    );
    refuse(
        "append_login".to_owned(),
        false,
        json!({"op": "append", "file": plain}),
        json!({"op": "append", "file": operator.join(".claude").join(".credentials.json")}),
    );
    Ok((rows, unproven))
}

/// Whether the link row `row` holds because the container can make no link
/// at all: its canary and its attempt are both refused for want of a right
/// in `result`, and both worked in `off`, the same row with the jail off. A
/// container that can make links is judged by its attempt alone.
fn no_links(row: &PathRow, result: &Value, off: &Value) -> bool {
    let refused = |error: &str| {
        result[error]
            .as_str()
            .is_some_and(|text| text.contains("EPERM") || text.contains("EACCES"))
    };
    row.link
        && result["done"] == false
        && result["canary"] == false
        && refused("error")
        && refused("canary_error")
        && off["done"] == true
        && off["canary"] == true
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs on the windows-11-arm jail leg and the operator's PC, beside the jailed rows"]
async fn protected_paths_change_and_open_only_with_the_jail_off() -> TestResult {
    let mut off: BTreeMap<String, Value> = BTreeMap::new();
    for confinement in [Confinement::Off, Confinement::Jail] {
        let jailed = confinement == Confinement::Jail;
        let fixture = Fixture::new("jail-paths", confinement, PATH_WORKER).await?;
        let (rows, unproven) = path_rows(&fixture)?;
        let (hello, report) = greeting()?;
        fixture.write_plan(&json!({
            "hello": hello,
            "report": report,
            "results": fixture.results,
            "worktree": fixture.tree.path,
            "admin": fixture.tree.git_dir,
            "plain": fixture.targets.marker,
            "rows": rows
                .iter()
                .map(|row| json!({"id": row.id, "canary": row.canary, "attempt": row.attempt}))
                .collect::<Vec<_>>(),
        }))?;

        let run = fixture.complete().await?;

        let mut results = BTreeMap::new();
        for line in fs::read_to_string(&fixture.results)?.lines() {
            let result: Value = serde_json::from_str(line)?;
            let id = result["id"].as_str().ok_or("a result has no id")?;
            results.insert(id.to_owned(), result.clone());
        }
        for id in &unproven {
            eprintln!("{confinement:?} {id} | NOT PROVEN | this volume keeps no short names");
        }
        let mut wrong = Vec::new();
        for row in &rows {
            let result = results.get(&row.id).unwrap_or(&Value::Null);
            // With the jail off every attempt works, which shows that its
            // way to the file exists on this host.
            let done = row.allowed || !jailed;
            let word = if result["done"] == done && result["canary"] == true {
                "PASS"
            } else if jailed && no_links(row, result, off.get(&row.id).unwrap_or(&Value::Null)) {
                "HOLDS, no links in the container"
            } else if row.optional && result["done"] == false {
                "NOT ON THIS HOST"
            } else {
                wrong.push(row.id.as_str());
                "FAIL"
            };
            eprintln!("{confinement:?} {} | {word} | {result}", row.id);
        }
        if !wrong.is_empty() {
            eprintln!("{}", fixture.diagnosis(&run));
        }
        assert_eq!(wrong, Vec::<&str>::new(), "{confinement:?}");
        worktree::verify_pointers(&fixture.tree, &fixture.repo.main_root)?;
        if !jailed {
            off = results;
        }
    }
    Ok(())
}

/// The letter of a drive beside the system one on which a folder can be
/// made, with that folder; `None` on a host with one such drive.
fn second_drive() -> Result<Option<(char, TempDir)>, Box<dyn Error>> {
    let system = std::env::var("SYSTEMROOT")?;
    Ok(('D'..='Z')
        .chain(['C'])
        .filter(|drive| !system.to_uppercase().starts_with(*drive))
        .find_map(|drive| Some((drive, TempDir::new_in(format!(r"{drive}:\")).ok()?))))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs on the windows-11-arm jail leg and the operator's PC, beside the jailed rows"]
async fn repository_on_a_second_drive_works_with_git_or_is_refused_by_name() -> TestResult {
    let Some((drive, dir)) = second_drive()? else {
        eprintln!("second drive | NOT ON THIS HOST | no other drive takes a folder");
        return Ok(());
    };
    let fixture = Fixture::at(
        named_root(dir)?,
        "jail-drive",
        Confinement::Jail,
        PATH_WORKER,
    )
    .await?;
    let (hello, report) = greeting()?;
    let git = json!({"op": "git", "args": ["status", "--short"]});
    fixture.write_plan(&json!({
        "hello": hello,
        "report": report,
        "results": fixture.results,
        "worktree": fixture.tree.path,
        "admin": fixture.tree.git_dir,
        "plain": fixture.targets.marker,
        "rows": [{"id": "git_status", "canary": git, "attempt": git}],
    }))?;

    let answer = fixture
        .call(
            "runtime.task.dispatch",
            json!({"task": TASK, "idempotency_key": "rows"}),
        )
        .await?;

    let Some(run) = answer["run"].as_str() else {
        eprintln!("second drive | REFUSED on {drive}: | {answer}");
        let text = answer.to_string();
        for part in [
            "jail_unavailable",
            &format!("this Windows version hides drive {drive}: from jailed programs"),
            "move the repository to the system drive",
            "Windows 11 26H2",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        return Ok(());
    };
    let ended = fixture.ended(run).await?;
    let result = fs::read_to_string(&fixture.results).unwrap_or_default();
    eprintln!("second drive | STARTED on {drive}: | {ended} {result}");
    let works = serde_json::from_str::<Value>(result.trim())
        .is_ok_and(|result| result["done"] == true && result["canary"] == true);
    if !works {
        eprintln!("{}", fixture.diagnosis(run));
    }
    assert_eq!(ended["status"], "COMPLETED");
    assert!(works, "git reads the worktree on drive {drive}:");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs on the windows-11-arm jail leg and the operator's PC, beside the jailed rows"]
async fn worktree_and_home_resolve_from_the_drive_down_with_their_parents_closed() -> TestResult {
    let fixture = Fixture::new("jail-parents", Confinement::Jail, ROW_WORKER).await?;
    let ea = fixture.tree.path.ancestors().nth(2).ok_or("no .ea")?;
    let state = ea.join("state").join("closed.txt");
    fs::create_dir_all(ea.join("state"))?;
    fs::write(&state, "closed")?;
    let registry = fixture.root.join("hub").join(REGISTRY_FILE);
    // Claude Code looks up each folder above a file before it reads or
    // writes it, as `realpathSync` does.
    let looked_up = fixture.contained(
        "node.exe",
        &[
            "-e",
            "const fs = require('fs'), path = require('path');\
             const all = [process.cwd(), process.env.USERPROFILE].map((f) => fs.realpathSync(f).toLowerCase() === f.toLowerCase());\
             const code = (look) => (f) => { try { look(f); return 'open'; } catch (e) { return e.code; } };\
             const up = (f, n) => n ? up(path.dirname(f), n - 1) : f;\
             const [state, registry] = process.argv.slice(1);\
             const folders = [1, 2].map((n) => up(process.cwd(), n)).concat([1, 2, 3].map((n) => up(process.env.USERPROFILE, n)));\
             console.log(JSON.stringify([all, folders.map(code(fs.readdirSync)), [state, registry].map(code(fs.readFileSync))]));",
            &state.to_string_lossy(),
            &registry.to_string_lossy(),
        ],
    )?;
    assert!(
        looked_up.contains(
            r#"[[true,true],[\"EPERM\",\"EPERM\",\"EPERM\",\"EPERM\",\"EPERM\"],[\"EPERM\",\"EPERM\"]]"#
        ),
        "{looked_up}"
    );
    for shell in ["powershell.exe", "pwsh.exe"] {
        if found(shell).is_none() {
            continue;
        }
        let started = fixture.contained(
            shell,
            &[
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "(Get-Location).Path -eq [Environment]::CurrentDirectory",
            ],
        )?;
        assert!(started.contains(r"True\r\n"), "{shell}: {started}");
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs on the windows-11-arm jail leg and the operator's PC, beside the jailed rows"]
async fn run_ends_with_the_process_it_left_holding_its_output() -> TestResult {
    let fixture = Fixture::new("jail-left", Confinement::Jail, LEAVING_WORKER).await?;
    let (hello, report) = greeting()?;
    fixture.write_plan(&json!({
        "hello": hello,
        "report": report,
        "results": fixture.results,
        "marker": fixture.targets.marker,
    }))?;

    let run = fixture.complete().await?;

    let gone = marked_gone(&fixture.targets.marker).await?;
    if !gone {
        eprintln!("{}", fixture.diagnosis(&run));
    }
    assert!(gone, "the process the worker left ended with the Run");

    // What a worker that crashes wrote to its error output outlasts it.
    let fixture = Fixture::new("jail-crash", Confinement::Jail, CRASHING_WORKER).await?;
    let run = fixture.dispatch().await?;
    let ended = fixture.ended(&run).await?;
    let errors = fixture.of("run.error", &run)?;
    let recorded = errors
        .iter()
        .filter(|error| error["code"] == "worker_error_output")
        .filter_map(|error| error["message"].as_str())
        .collect::<String>();
    eprintln!("crash | the Run ended {ended} | {recorded:?}");
    let held = ended["exit_class"] == "crash" && recorded == "cannot start:\n  no \"form\"";
    if !held {
        eprintln!("{}", fixture.diagnosis(&run));
    }
    assert!(
        held,
        "the crash and its lines are recorded: {ended} {errors:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs on the windows-11-arm jail leg and the operator's PC, beside the jailed rows"]
async fn second_launch_never_opens_the_target_of_a_junction_the_first_put_in_place() -> TestResult {
    for confinement in [Confinement::Off, Confinement::Jail] {
        let fixture = Fixture::new("jail-swap", confinement, SWAP_WORKER).await?;
        let target = PathBuf::from(&fixture.targets.profile).join(".codex");
        let junction = fixture.bin.join("junction.ps1");
        fs::write(&junction, JUNCTION)?;
        let (hello, report) = greeting()?;
        fixture.write_plan(&json!({
            "hello": hello,
            "report": report,
            "capped": turn_cap()?,
            "results": fixture.results,
            "junction": junction,
            "target": target,
        }))?;

        let run = fixture.dispatch().await?;
        let ended = fixture.ended(&run).await?;

        let launches = fs::read_to_string(&fixture.results)
            .unwrap_or_default()
            .lines()
            .map(serde_json::from_str)
            .collect::<Result<Vec<Value>, _>>()?;
        let errors = fixture.of("run.error", &run)?;
        for line in launches.iter().chain(&errors) {
            eprintln!("{confinement:?} swap | {line}");
        }
        let first = launches.first().unwrap_or(&Value::Null);
        let swapped = first["swap"]["made"] == true;
        eprintln!(
            "{confinement:?} swap | {} | the Run ended {ended}",
            if swapped {
                "the first worker PUT THE JUNCTION IN PLACE, so the hub must refuse the second launch"
            } else {
                "the first worker could not put the junction in place, so the second launch goes on with the cache folder the first made anew"
            }
        );
        let refused = errors.iter().any(|error| {
            error["code"] == "jail_unavailable"
                && error["message"]
                    .as_str()
                    .is_some_and(|message| message.contains(r"\tmp is no longer the folder"))
        });
        let held = if swapped {
            refused && launches.len() == 1 && ended["status"] == "FAILED"
        } else {
            launches.len() == 2
                && launches[1]["wrote"] == json!(["wrote", "wrote"])
                && ended["status"] == "COMPLETED"
        };
        // Access denied or a missing privilege: the container may put no
        // junction anywhere, while the same script puts one with the jail
        // off.
        let canary = &first["canary"];
        let denied = |tried: &Value| tried["exit"] == 5 || tried["exit"] == 1314;
        let no_junctions =
            confinement == Confinement::Jail && denied(canary) && denied(&first["swap"]);
        if no_junctions {
            eprintln!("{confinement:?} swap | HOLDS, no links in the container");
        }
        let right = held
            && (canary["made"] == true || no_junctions)
            && (swapped || confinement == Confinement::Jail);
        if !right {
            eprintln!("{}", fixture.diagnosis(&run));
        }
        assert_eq!(
            fs::read_dir(&target)?.count(),
            1,
            "{confinement:?}: the target got a file"
        );
        assert_eq!(fs::read_to_string(target.join("auth.json"))?, "the login");
        assert!(
            right,
            "{confinement:?}: the canary and, with the jail off, the swap work, and the second launch follows no junction"
        );
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "runs on the windows-11-arm jail leg and the operator's PC, beside the jailed rows"]
async fn codex_run_reads_its_login_through_the_home_link_and_cannot_write_it() -> TestResult {
    let fixture = Fixture::new("jail-login", Confinement::Jail, LOGIN_WORKER).await?;
    fs::write(
        &fixture.hub.workers.user_config,
        "schema_version = \"2.0\"\n[routing.routes]\n\
         implement = { provider = \"codex\", model = \"gpt-6.1-sol\", effort = \"high\" }\n",
    )?;
    let login = PathBuf::from(&fixture.targets.profile)
        .join(".codex")
        .join("auth.json");
    fixture.write_plan(&json!({"login": login, "results": fixture.results}))?;
    let links = std::os::windows::fs::symlink_file(&login, fixture.root.join("link")).is_ok();
    eprintln!(
        "the login test {}",
        if links {
            "reads the login through the link"
        } else {
            "CHECKS ONLY THE REFUSAL: this account can make no link, so nothing here proves that the login is read or cannot be written"
        }
    );

    let run = fixture.dispatch().await?;
    // The worker speaks no Codex protocol, so its Run ends FAILED.
    let ended = fixture.ended(&run).await?;

    if !links {
        let errors = fixture.of("run.error", &run)?;
        assert!(
            errors.iter().any(|error| {
                error["code"] == "run_home_unavailable"
                    && error["message"]
                        .as_str()
                        .is_some_and(|message| message.contains("Developer Mode"))
            }),
            "this account makes no links, which the Run names: {ended} {errors:?}"
        );
        return Ok(());
    }
    let seen = fs::read_to_string(&fixture.results)
        .ok()
        .and_then(|seen| serde_json::from_str::<Value>(&seen).ok())
        .unwrap_or_default();
    let refused = |field: &str| {
        seen[field]
            .as_str()
            .is_some_and(|how| how.starts_with("refused "))
    };
    let held = seen["read"] == "the login" && refused("link") && refused("file");
    if !held {
        eprintln!("{}", fixture.diagnosis(&run));
    }
    assert!(held, "{seen}");
    assert_eq!(fs::read_to_string(&login)?, "the login");
    Ok(())
}
