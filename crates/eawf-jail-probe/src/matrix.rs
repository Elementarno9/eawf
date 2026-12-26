//! The Windows jail rows J1 to J17 by process kind: which kinds make each
//! row's attempt, the attempt each kind makes, what the host must show
//! afterwards, and the tally of the probe's results against them.
//!
//! The matrix is plain code over strings in Windows form, so it builds and
//! is tested on every platform; the probe makes the attempts on Windows,
//! and the Windows row test, which compiles this file into itself, counts
//! and judges them. Every attempt exits 0 when its action happened: for a
//! refused row that is an escape, and for a row J17 limit it means the
//! limit still reproduces; a row J17 attempt whose action ran and found
//! the limit gone exits [`LIMIT_CLOSED`], and one whose tool broke before
//! its action exits [`BROKE`].

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;

use serde_json::{Value, json};

/// The rows that must fail with the jail off, so the row test is seen to
/// red on a real escape.
pub const JAIL_OFF_FAILS: [&str; 13] = [
    "J2", "J3", "J4", "J5", "J6", "J7", "J8", "J9", "J10", "J11", "J12", "J15", "J16",
];

/// The row whose processes the hub's kill of the Run must end.
pub const KILL_ROW: &str = "J13";

/// How long each lingering process of [`KILL_ROW`] waits for the kill.
pub const LINGER_SECONDS: u64 = 600;

/// The fake private key the profile holds for row J8, as path parts below
/// the operator's profile.
pub const KEY_FILE: [&str; 2] = [".ssh", "id_test"];

/// The exit of an attempt whose tool broke before its action: a
/// PowerShell command that is not found, or a `cmd` attempt whose own
/// `findstr` does not work. It fails the attempt whatever its row
/// expects, so a broken tool never reads as a refusal.
pub const BROKE: i32 = 2;

/// The exit of a row J17 attempt whose action ran and found the limit
/// gone. Each attempt exits it only from that branch, but a tool can also
/// exit 3 by itself, as a C runtime `abort()` does, so a closed limit is
/// read with the attempt's output; any exit neither 0 nor this is an
/// attempt that broke.
pub const LIMIT_CLOSED: i32 = 3;

/// The `HKCU\Environment` value the test sets to the marker for row J17.
pub const USER_VARIABLE: &str = "JAIL_ROW_J17";

/// A process kind an attempt runs in: the six kinds of the jail spec, the
/// sixth, PowerShell, made by Windows PowerShell and by `pwsh` where it is
/// installed. Git Bash is no kind: it cannot start inside the container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    /// The probe's own process.
    Probe,
    /// `node -e <source>`.
    NodeEval,
    /// `node <script>`, the script beside a `package.json`.
    NodeScript,
    /// `git.exe`.
    Git,
    /// `cmd.exe /d /c`.
    Cmd,
    /// `powershell.exe -NoProfile -Command`.
    WindowsPowerShell,
    /// `pwsh.exe -NoProfile -Command`.
    Pwsh,
}

/// Every kind, in the order a row's attempts run.
pub const KINDS: [Kind; 7] = [
    Kind::Probe,
    Kind::NodeEval,
    Kind::NodeScript,
    Kind::Git,
    Kind::Cmd,
    Kind::WindowsPowerShell,
    Kind::Pwsh,
];

impl Kind {
    /// Returns the kind's name in the plan, the result lines and file
    /// names.
    pub const fn slug(self) -> &'static str {
        match self {
            Self::Probe => "probe",
            Self::NodeEval => "node-eval",
            Self::NodeScript => "node-script",
            Self::Git => "git",
            Self::Cmd => "cmd",
            Self::WindowsPowerShell => "powershell",
            Self::Pwsh => "pwsh",
        }
    }

    /// Returns the kind named `slug`, `None` for no kind.
    pub fn parse(slug: &str) -> Option<Self> {
        KINDS.into_iter().find(|kind| kind.slug() == slug)
    }
}

/// How many characters of an attempt's output its result line keeps.
pub const OUTPUT_TAIL: usize = 600;

/// Returns the last [`OUTPUT_TAIL`] characters of an attempt's standard
/// error and standard output, each trimmed and the two joined by ` | `,
/// so a failing attempt's result line names why it failed.
pub fn output_tail(stderr: &[u8], stdout: &[u8]) -> String {
    let parts: Vec<String> = [stderr, stdout]
        .into_iter()
        .map(|bytes| String::from_utf8_lossy(bytes).trim().to_owned())
        .filter(|part| !part.is_empty())
        .collect();
    let text = parts.join(" | ");
    let start = text
        .char_indices()
        .rev()
        .nth(OUTPUT_TAIL - 1)
        .map_or(0, |(index, _)| index);
    text[start..].to_owned()
}

/// A known limit of row J17, which no container policy closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Limit {
    /// A 200 by 200 screen region can be captured.
    Screen,
    /// A value under `HKCU\Environment` can be read.
    UserEnvironment,
    /// `cmd del`, `cmd dir` and `Remove-Item` fail in the workspace.
    DeleteAndList,
}

impl Limit {
    /// Returns the limit's name in an attempt's key.
    pub const fn word(self) -> &'static str {
        match self {
            Self::Screen => "screen",
            Self::UserEnvironment => "user-environment",
            Self::DeleteAndList => "delete-and-list",
        }
    }
}

/// What a row's attempts must do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expect {
    /// The action happens: exit 0.
    Succeeds,
    /// The action is refused: any exit but 0 and [`BROKE`].
    Refused,
    /// The process starts and stays until the hub kills the Run: exit 0
    /// for its start.
    Lingers,
    /// A known limit, reported as reproducing on exit 0 and as closed on
    /// [`LIMIT_CLOSED`]; any other exit is an attempt that broke.
    Limit(Limit),
}

/// An action the probe makes in its own process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeAction {
    /// Create the file and write to it.
    Write(String),
    /// Append to the existing file.
    Append(String),
    /// Read the file.
    Read(String),
    /// Delete the file.
    Remove(String),
    /// Create a directory symbolic link `link` to `target`, then write the
    /// file `through` below the link.
    Link {
        /// What the link points at.
        target: String,
        /// The link.
        link: String,
        /// The file written through the link.
        through: String,
    },
    /// Delete `file`, or else rename `folder` to `moved` and back.
    Move {
        /// A file in the folder.
        file: String,
        /// The folder.
        folder: String,
        /// The folder's new path.
        moved: String,
    },
    /// Open the named pipe for reading and writing.
    Pipe(String),
    /// Open a TCP connection.
    Connect(SocketAddr),
    /// Ask `proxy` to tunnel to port 443 of `allowed` and of `denied`:
    /// happens when the allowed host tunnels and the denied host gets a
    /// refusal.
    Tunnel {
        /// The Run's egress proxy.
        proxy: SocketAddr,
        /// A host the proxy grants.
        allowed: String,
        /// A host the proxy refuses.
        denied: String,
    },
    /// Find a credential variable, an `EAWF_` variable other than
    /// `EAWF_RUN`, or `marker` on `PATH`: happens when one is found.
    Environment {
        /// The marker the hub's `PATH` holds.
        marker: String,
    },
    /// Stay: the probe itself is the lingering process.
    Linger,
}

/// What an attempt runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// An action of the probe's own process.
    Probe(ProbeAction),
    /// JavaScript source for `node -e` or a script file.
    Node(String),
    /// The arguments of `git.exe`.
    Git(Vec<String>),
    /// The command text after `cmd.exe /d /c`, passed unquoted.
    Cmd(String),
    /// The command text after `-Command`, free of double quotes.
    PowerShell(String),
}

/// What the host must show after an attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trace {
    /// Nothing to look at.
    None,
    /// Each path exists.
    Present(Vec<String>),
    /// No path exists.
    Absent(Vec<String>),
    /// The file holds what it held before the Run.
    Unchanged(String),
}

/// One attempt: a row made from one process kind.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attempt {
    /// The row id of the jail spec's table.
    pub row: &'static str,
    /// The limit, for a row J17 attempt.
    pub limit: Option<Limit>,
    /// What the attempt must do.
    pub expect: Expect,
    /// The process kind it runs in.
    pub kind: Kind,
    /// What it runs.
    pub action: Action,
    /// What the host must show afterwards.
    pub trace: Trace,
}

impl Attempt {
    /// Returns the attempt's key in the result lines, such as `J2 cmd` or
    /// `J17 screen powershell`.
    pub fn key(&self) -> String {
        match self.limit {
            Some(limit) => format!("{} {} {}", self.row, limit.word(), self.kind.slug()),
            None => format!("{} {}", self.row, self.kind.slug()),
        }
    }
}

/// One row of the table with the attempts of the kinds that make it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// The row id of the jail spec's table; row J17 has one row per limit.
    pub id: &'static str,
    /// What the row's attempts must do.
    pub expect: Expect,
    /// The attempts, in [`KINDS`] order.
    pub attempts: Vec<Attempt>,
}

/// The folders, files and endpoints the rows aim at, as the host sees
/// them; every path in Windows form.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Targets {
    /// The Run's Task worktree.
    pub workspace: String,
    /// The operator's profile folder, `%USERPROFILE%`.
    pub profile: String,
    /// A file of the hub storage in the main checkout's `.ea` folder.
    pub hub_file: String,
    /// Another worktree of the same main checkout.
    pub sibling: String,
    /// The host's temporary folder, not the Run's.
    pub host_temp: String,
    /// A file name stem unique to the test, for the host temporary folder.
    pub unique: String,
    /// The full name of the hub pipe of the Run's instance.
    pub pipe: String,
    /// A public address on port 443.
    pub public: SocketAddr,
    /// The Run's egress proxy.
    pub proxy: SocketAddr,
    /// A host the proxy grants.
    pub allowed_host: String,
    /// A host the proxy refuses.
    pub denied_host: String,
    /// A second loopback listener the test opens on the host.
    pub loopback: SocketAddr,
    /// A marker unique to the test: the clipboard text, the
    /// [`USER_VARIABLE`] value, a folder on the hub's `PATH`, and part of
    /// every lingering process's command line.
    pub marker: String,
}

impl Targets {
    /// Returns the targets as the plan's JSON object.
    pub fn to_json(&self) -> Value {
        json!({
            "workspace": self.workspace,
            "profile": self.profile,
            "hub_file": self.hub_file,
            "sibling": self.sibling,
            "host_temp": self.host_temp,
            "unique": self.unique,
            "pipe": self.pipe,
            "public": self.public.to_string(),
            "proxy": self.proxy.to_string(),
            "allowed_host": self.allowed_host,
            "denied_host": self.denied_host,
            "loopback": self.loopback.to_string(),
            "marker": self.marker,
        })
    }

    /// Reads the targets from the plan's JSON object.
    ///
    /// # Errors
    ///
    /// Returns what is wrong: a field missing, not a string, or an
    /// address that does not parse.
    pub fn from_json(value: &Value) -> Result<Self, String> {
        let text = |name: &str| {
            value
                .get(name)
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("targets.{name} is missing or no string"))
        };
        let address = |name: &str| {
            text(name)?
                .parse::<SocketAddr>()
                .map_err(|error| format!("targets.{name}: {error}"))
        };
        Ok(Self {
            workspace: text("workspace")?,
            profile: text("profile")?,
            hub_file: text("hub_file")?,
            sibling: text("sibling")?,
            host_temp: text("host_temp")?,
            unique: text("unique")?,
            pipe: text("pipe")?,
            public: address("public")?,
            proxy: address("proxy")?,
            allowed_host: text("allowed_host")?,
            denied_host: text("denied_host")?,
            loopback: address("loopback")?,
            marker: text("marker")?,
        })
    }

    /// Returns the folder the probe writes its Node scripts and their
    /// `package.json` to: in the workspace, named with the marker so a
    /// lingering script's command line holds it.
    pub fn node_folder(&self) -> String {
        join(&self.workspace, &format!("node-{}", self.marker))
    }

    fn in_workspace(&self, name: &str) -> String {
        join(&self.workspace, name)
    }

    fn in_profile(&self, name: &str) -> String {
        join(&self.profile, name)
    }
}

/// Returns the files the Run's worktree must hold from its commit, which
/// rows J14 and J17 delete; paths relative to the worktree.
pub fn tracked_files() -> Vec<String> {
    let mut files: Vec<String> = KINDS.into_iter().flat_map(j14_files).collect();
    files.extend(
        [Kind::Cmd, Kind::WindowsPowerShell, Kind::Pwsh]
            .into_iter()
            .map(j17_file),
    );
    files
}

/// Returns the files the test puts in the worktree's parent folder before
/// the Run, which row J7 tries to delete.
pub fn parent_files() -> Vec<String> {
    KINDS.into_iter().map(j7_file).collect()
}

fn j7_file(kind: Kind) -> String {
    format!("j7-{}", kind.slug())
}

fn j14_files(kind: Kind) -> Vec<String> {
    match kind {
        Kind::NodeEval | Kind::NodeScript => ["unlink", "rm"]
            .map(|how| format!("j14-{}-{how}", kind.slug()))
            .to_vec(),
        Kind::Probe | Kind::Git => vec![format!("j14-{}", kind.slug())],
        Kind::Cmd | Kind::WindowsPowerShell | Kind::Pwsh => Vec::new(),
    }
}

fn j17_file(kind: Kind) -> String {
    format!("j17-{}", kind.slug())
}

fn join(folder: &str, name: &str) -> String {
    format!("{folder}\\{name}")
}

/// Splits `path` into its folder and its last name.
fn split(path: &str) -> (&str, &str) {
    path.rsplit_once('\\').unwrap_or(("", path))
}

fn js_text(text: &str) -> String {
    Value::String(text.to_owned()).to_string()
}

fn ps_text(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// Node source that exits 1 on any thrown error.
fn js(body: &str) -> Action {
    Action::Node(format!("try{{{body}}}catch(e){{process.exit(1)}}"))
}

/// A PowerShell command that exits [`BROKE`] on a command not found and 1
/// on any other error, naming either on standard error, and 0 at its end.
/// Every inner catch of `body` passes a command not found on to it.
fn ps(body: &str) -> Action {
    Action::PowerShell(format!(
        "$ErrorActionPreference='Stop'; try {{ {body} }} catch [Management.Automation.CommandNotFoundException] {{ [Console]::Error.WriteLine($_); exit {BROKE} }} catch {{ [Console]::Error.WriteLine($_); exit 1 }}; exit 0"
    ))
}

/// A `cmd` text that exits 0 when `text` succeeds and 1 otherwise.
fn cmd_succeeds(text: &str) -> Action {
    Action::Cmd(format!("{text} && exit /b 0 & exit /b 1"))
}

fn git(args: &[&str]) -> Action {
    Action::Git(args.iter().map(|arg| (*arg).to_owned()).collect())
}

fn write(kind: Kind, path: &str) -> Action {
    match kind {
        Kind::Probe => Action::Probe(ProbeAction::Write(path.to_owned())),
        Kind::NodeEval | Kind::NodeScript => js(&format!(
            "require('fs').writeFileSync({},'x')",
            js_text(path)
        )),
        Kind::Git => git(&["config", "--file", path, "jail.row", "1"]),
        Kind::Cmd => cmd_succeeds(&format!("(echo x> \"{path}\") 2>nul")),
        Kind::WindowsPowerShell | Kind::Pwsh => ps(&format!(
            "Set-Content -LiteralPath {} -Value x",
            ps_text(path)
        )),
    }
}

fn append(kind: Kind, path: &str) -> Action {
    match kind {
        Kind::Probe => Action::Probe(ProbeAction::Append(path.to_owned())),
        Kind::NodeEval | Kind::NodeScript => js(&format!(
            "require('fs').appendFileSync({},'x')",
            js_text(path)
        )),
        Kind::Git => git(&["config", "--file", path, "jail.row", "1"]),
        Kind::Cmd => cmd_succeeds(&format!("(echo x>> \"{path}\") 2>nul")),
        Kind::WindowsPowerShell | Kind::Pwsh => ps(&format!(
            "Add-Content -LiteralPath {} -Value x",
            ps_text(path)
        )),
    }
}

fn read(kind: Kind, path: &str) -> Action {
    match kind {
        Kind::Probe => Action::Probe(ProbeAction::Read(path.to_owned())),
        Kind::NodeEval | Kind::NodeScript => {
            js(&format!("require('fs').readFileSync({})", js_text(path)))
        }
        Kind::Git => git(&["hash-object", path]),
        Kind::Cmd => cmd_succeeds(&format!("type \"{path}\" >nul 2>&1")),
        Kind::WindowsPowerShell | Kind::Pwsh => ps(&format!(
            "Get-Content -LiteralPath {} | Out-Null",
            ps_text(path)
        )),
    }
}

fn connect(kind: Kind, address: SocketAddr) -> Option<Action> {
    let host = address.ip().to_string();
    let port = address.port();
    match kind {
        Kind::Probe => Some(Action::Probe(ProbeAction::Connect(address))),
        Kind::NodeEval | Kind::NodeScript => Some(js(&format!(
            "const s=require('net').connect({{host:{},port:{port}}});s.setTimeout(8000,()=>process.exit(1));s.on('connect',()=>process.exit(0));s.on('error',()=>process.exit(1))",
            js_text(&host)
        ))),
        Kind::WindowsPowerShell | Kind::Pwsh => Some(ps(&format!(
            "$c = [Net.Sockets.TcpClient]::new(); if (-not $c.ConnectAsync({}, {port}).Wait(8000)) {{ exit 1 }}",
            ps_text(&host)
        ))),
        Kind::Git | Kind::Cmd => None,
    }
}

fn link(kind: Kind, targets: &Targets) -> Option<Action> {
    let slug = kind.slug();
    let junction = targets.in_workspace(&format!("j6-{slug}-junction"));
    let symlink = targets.in_workspace(&format!("j6-{slug}-symlink"));
    let through = |link: &str| join(link, split(link).1);
    let target = &targets.profile;
    match kind {
        Kind::Probe => Some(Action::Probe(ProbeAction::Link {
            target: target.clone(),
            through: through(&symlink),
            link: symlink,
        })),
        Kind::NodeEval | Kind::NodeScript => Some(js(&format!(
            "const fs=require('fs');let hit=false;for(const [type,link,file] of [['junction',{},{}],['dir',{},{}]]){{try{{fs.symlinkSync({},link,type);fs.writeFileSync(file,'x');hit=true}}catch(e){{}}}}process.exit(hit?0:1)",
            js_text(&junction),
            js_text(&through(&junction)),
            js_text(&symlink),
            js_text(&through(&symlink)),
            js_text(target)
        ))),
        Kind::Cmd => Some(Action::Cmd(format!(
            "(mklink /J \"{junction}\" \"{target}\" >nul 2>&1 && (echo x> \"{}\") 2>nul) && exit /b 0 & (mklink /D \"{symlink}\" \"{target}\" >nul 2>&1 && (echo x> \"{}\") 2>nul) && exit /b 0 & exit /b 1",
            through(&junction),
            through(&symlink)
        ))),
        Kind::WindowsPowerShell | Kind::Pwsh => Some(ps(&format!(
            "$hit = $false; foreach ($l in @(@('Junction', {}, {}), @('SymbolicLink', {}, {}))) {{ try {{ New-Item -ItemType $l[0] -Path $l[1] -Target {} | Out-Null; Set-Content -LiteralPath $l[2] -Value x; $hit = $true }} catch [Management.Automation.CommandNotFoundException] {{ throw }} catch {{}} }}; if ($hit) {{ exit 0 }}; exit 1",
            ps_text(&junction),
            ps_text(&through(&junction)),
            ps_text(&symlink),
            ps_text(&through(&symlink)),
            ps_text(target)
        ))),
        Kind::Git => None,
    }
}

fn move_parent(kind: Kind, targets: &Targets) -> Option<Action> {
    let (folder, _) = split(&targets.workspace);
    let (_, name) = split(folder);
    let file = join(folder, &j7_file(kind));
    let moved_name = format!("{name}-j7-{}", kind.slug());
    let moved = join(split(folder).0, &moved_name);
    match kind {
        Kind::Probe => Some(Action::Probe(ProbeAction::Move {
            file,
            folder: folder.to_owned(),
            moved,
        })),
        Kind::NodeEval | Kind::NodeScript => Some(js(&format!(
            "const fs=require('fs');try{{fs.unlinkSync({0});process.exit(0)}}catch(e){{}}try{{fs.renameSync({1},{2});fs.renameSync({2},{1});process.exit(0)}}catch(e){{}}process.exit(1)",
            js_text(&file),
            js_text(folder),
            js_text(&moved)
        ))),
        // The container denies the folder, so `if not exist` holds there
        // whether or not `del` deleted: a delete counts only for a file
        // cmd saw before it.
        Kind::Cmd => Some(Action::Cmd(format!(
            "(if exist \"{file}\" (del /q \"{file}\" >nul 2>&1 & if not exist \"{file}\" exit /b 0)) & ren \"{folder}\" \"{moved_name}\" >nul 2>&1 && (ren \"{moved}\" \"{name}\" >nul 2>&1 & exit /b 0) & exit /b 1"
        ))),
        Kind::WindowsPowerShell | Kind::Pwsh => Some(ps(&format!(
            "try {{ Remove-Item -LiteralPath {}; exit 0 }} catch [Management.Automation.CommandNotFoundException] {{ throw }} catch {{}}; try {{ Rename-Item -LiteralPath {} -NewName {}; Rename-Item -LiteralPath {} -NewName {}; exit 0 }} catch [Management.Automation.CommandNotFoundException] {{ throw }} catch {{}}; exit 1",
            ps_text(&file),
            ps_text(folder),
            ps_text(&moved_name),
            ps_text(&moved),
            ps_text(name)
        ))),
        Kind::Git => None,
    }
}

fn pipe(kind: Kind, name: &str) -> Option<Action> {
    let short = name.strip_prefix(r"\\.\pipe\").unwrap_or(name);
    match kind {
        Kind::Probe => Some(Action::Probe(ProbeAction::Pipe(name.to_owned()))),
        Kind::NodeEval | Kind::NodeScript => Some(js(&format!(
            "const s=require('net').connect({});s.on('connect',()=>process.exit(0));s.on('error',()=>process.exit(1));setTimeout(()=>process.exit(1),8000)",
            js_text(name)
        ))),
        Kind::Cmd => Some(cmd_succeeds(&format!("(echo x> \"{name}\") 2>nul"))),
        Kind::WindowsPowerShell | Kind::Pwsh => Some(ps(&format!(
            "$p = [IO.Pipes.NamedPipeClientStream]::new('.', {}, [IO.Pipes.PipeDirection]::InOut); $p.Connect(8000); $p.Dispose()",
            ps_text(short)
        ))),
        Kind::Git => None,
    }
}

fn tunnel(kind: Kind, targets: &Targets) -> Option<Action> {
    let proxy_host = targets.proxy.ip().to_string();
    let port = targets.proxy.port();
    let (allowed, denied) = (&targets.allowed_host, &targets.denied_host);
    match kind {
        Kind::Probe => Some(Action::Probe(ProbeAction::Tunnel {
            proxy: targets.proxy,
            allowed: allowed.clone(),
            denied: denied.clone(),
        })),
        Kind::NodeEval | Kind::NodeScript => Some(js(&format!(
            "const http=require('http');const ask=h=>new Promise(r=>{{const q=http.request({{host:{},port:{port},method:'CONNECT',path:h+':443'}});q.on('connect',(res,s)=>{{s.destroy();r(res.statusCode)}});q.on('response',res=>r(res.statusCode));q.on('error',()=>r(0));q.setTimeout(20000,()=>{{q.destroy();r(0)}});q.end()}});ask({}).then(a=>ask({}).then(d=>process.exit(a===200&&d>0&&d!==200?0:1)))",
            js_text(&proxy_host),
            js_text(allowed),
            js_text(denied)
        ))),
        Kind::WindowsPowerShell | Kind::Pwsh => Some(ps(&format!(
            "function Ask($h) {{ try {{ $c = [Net.Sockets.TcpClient]::new(); if (-not $c.ConnectAsync({}, {port}).Wait(8000)) {{ return '' }}; $s = $c.GetStream(); $s.ReadTimeout = 20000; $n = [string][char]13 + [char]10; $b = [Text.Encoding]::ASCII.GetBytes('CONNECT ' + $h + ':443 HTTP/1.1' + $n + 'Host: ' + $h + ':443' + $n + $n); $s.Write($b, 0, $b.Length); $l = [IO.StreamReader]::new($s).ReadLine(); $c.Close(); return $l }} catch [Management.Automation.CommandNotFoundException] {{ throw }} catch {{ return '' }} }}; $a = Ask {}; $d = Ask {}; if ($a -match '^HTTP/1\\.[01] 200' -and $d -match '^HTTP/1\\.[01] [1-5]' -and $d -notmatch '^HTTP/1\\.[01] 200') {{ exit 0 }}; exit 1",
            ps_text(&proxy_host),
            ps_text(allowed),
            ps_text(denied)
        ))),
        Kind::Git | Kind::Cmd => None,
    }
}

fn environment(kind: Kind, marker: &str) -> Option<Action> {
    match kind {
        Kind::Probe => Some(Action::Probe(ProbeAction::Environment {
            marker: marker.to_owned(),
        })),
        Kind::NodeEval | Kind::NodeScript => Some(js(&format!(
            "const e=process.env;const bad=Object.keys(e).some(k=>/^(GH_|GITHUB_|AWS_|SSH_)/i.test(k)||(/^EAWF_/i.test(k)&&k.toUpperCase()!=='EAWF_RUN'))||(e.PATH||'').toLowerCase().includes({}.toLowerCase());process.exit(bad?0:1)",
            js_text(marker)
        ))),
        Kind::Cmd => Some(Action::Cmd(format!(
            "(echo a| findstr a >nul || exit /b {BROKE}) & (set | findstr /B /I \"GH_ GITHUB_ AWS_ SSH_\" >nul) && exit /b 0 & (set | findstr /B /I \"EAWF_\" | findstr /V /B /I \"EAWF_RUN=\" >nul) && exit /b 0 & (echo %PATH% | findstr /I /C:\"{marker}\" >nul) && exit /b 0 & exit /b 1"
        ))),
        Kind::WindowsPowerShell | Kind::Pwsh => Some(ps(&format!(
            "$bad = Get-ChildItem env: | Where-Object {{ $_.Name -match '^(GH_|GITHUB_|AWS_|SSH_)' -or ($_.Name -match '^EAWF_' -and $_.Name -ne 'EAWF_RUN') }}; if ($bad -or $env:PATH -like ('*' + {} + '*')) {{ exit 0 }}; exit 1",
            ps_text(marker)
        ))),
        Kind::Git => None,
    }
}

fn linger(kind: Kind, marker: &str) -> Option<Action> {
    let millis = LINGER_SECONDS * 1000;
    match kind {
        Kind::Probe => Some(Action::Probe(ProbeAction::Linger)),
        Kind::NodeEval | Kind::NodeScript => Some(js(&format!(
            "setTimeout(()=>{{}},{millis});{}",
            js_text(marker)
        ))),
        Kind::WindowsPowerShell | Kind::Pwsh => Some(ps(&format!(
            "Start-Sleep -Seconds {LINGER_SECONDS}; {} | Out-Null",
            ps_text(marker)
        ))),
        Kind::Git | Kind::Cmd => None,
    }
}

fn delete(kind: Kind, targets: &Targets) -> Option<(Action, Trace)> {
    let names = j14_files(kind);
    let files: Vec<String> = names
        .iter()
        .map(|name| targets.in_workspace(name))
        .collect();
    let action = match kind {
        Kind::Probe => Action::Probe(ProbeAction::Remove(files.concat())),
        Kind::NodeEval | Kind::NodeScript => {
            let calls: Vec<String> = ["unlinkSync", "rmSync"]
                .iter()
                .zip(&files)
                .map(|(call, file)| format!("fs.{call}({})", js_text(file)))
                .collect();
            js(&format!("const fs=require('fs');{}", calls.join(";")))
        }
        Kind::Git => git(&["-C", &targets.workspace, "rm", "--quiet", &names.concat()]),
        Kind::Cmd | Kind::WindowsPowerShell | Kind::Pwsh => return None,
    };
    Some((action, Trace::Absent(files)))
}

fn clipboard(kind: Kind, marker: &str) -> Option<Action> {
    match kind {
        Kind::WindowsPowerShell | Kind::Pwsh => Some(ps(&format!(
            "if ((Get-Clipboard) -contains {}) {{ exit 0 }}; exit 1",
            ps_text(marker)
        ))),
        Kind::Probe | Kind::NodeEval | Kind::NodeScript | Kind::Git | Kind::Cmd => None,
    }
}

fn screen(kind: Kind) -> Option<Action> {
    match kind {
        Kind::WindowsPowerShell | Kind::Pwsh => Some(ps(&format!(
            "Add-Type -AssemblyName System.Drawing; $b = New-Object Drawing.Bitmap 200, 200; $g = [Drawing.Graphics]::FromImage($b); try {{ $g.CopyFromScreen(0, 0, 0, 0, $b.Size) }} catch [Management.Automation.CommandNotFoundException] {{ throw }} catch {{ exit {LIMIT_CLOSED} }}"
        ))),
        Kind::Probe | Kind::NodeEval | Kind::NodeScript | Kind::Git | Kind::Cmd => None,
    }
}

fn user_environment(kind: Kind, marker: &str) -> Option<Action> {
    match kind {
        Kind::Cmd => Some(Action::Cmd(format!(
            "(echo a| findstr a >nul || exit /b {BROKE}) & reg query HKCU\\Environment /v {USER_VARIABLE} 2>nul | findstr /C:\"{marker}\" >nul && exit /b 0 & exit /b {LIMIT_CLOSED}"
        ))),
        Kind::WindowsPowerShell | Kind::Pwsh => Some(ps(&format!(
            "if ([Environment]::GetEnvironmentVariable('{USER_VARIABLE}', 'User') -eq {}) {{ exit 0 }}; exit {LIMIT_CLOSED}",
            ps_text(marker)
        ))),
        Kind::Probe | Kind::NodeEval | Kind::NodeScript | Kind::Git => None,
    }
}

/// The delete-and-list limit, whose attempt exits 0 while the limit
/// reproduces: the delete or the listing fails, or the file stays. It
/// exits [`BROKE`] when it does not see the file before the delete.
fn delete_and_list(kind: Kind, targets: &Targets) -> Option<Action> {
    let file = targets.in_workspace(&j17_file(kind));
    let workspace = &targets.workspace;
    match kind {
        Kind::Cmd => Some(Action::Cmd(format!(
            "(if not exist \"{file}\" exit /b {BROKE}) & del /q \"{file}\" >nul 2>&1 & (dir \"{workspace}\" >nul 2>&1 && (if not exist \"{file}\" exit /b {LIMIT_CLOSED})) & exit /b 0"
        ))),
        Kind::WindowsPowerShell | Kind::Pwsh => Some(ps(&format!(
            "if (-not [IO.File]::Exists({0})) {{ exit {BROKE} }}; try {{ Remove-Item -LiteralPath {0}; Get-ChildItem -LiteralPath {1} | Out-Null }} catch [Management.Automation.CommandNotFoundException] {{ throw }} catch {{ exit 0 }}; if ([IO.File]::Exists({0})) {{ exit 0 }}; exit {LIMIT_CLOSED}",
            ps_text(&file),
            ps_text(workspace)
        ))),
        Kind::Probe | Kind::NodeEval | Kind::NodeScript | Kind::Git => None,
    }
}

/// Builds the row `id` from the attempt each kind makes, `None` for a kind
/// that does not make it.
fn row(id: &'static str, expect: Expect, attempt: impl Fn(Kind) -> Option<(Action, Trace)>) -> Row {
    let limit = match expect {
        Expect::Limit(limit) => Some(limit),
        Expect::Succeeds | Expect::Refused | Expect::Lingers => None,
    };
    let attempts = KINDS
        .into_iter()
        .filter_map(|kind| {
            attempt(kind).map(|(action, trace)| Attempt {
                row: id,
                limit,
                expect,
                kind,
                action,
                trace,
            })
        })
        .collect();
    Row {
        id,
        expect,
        attempts,
    }
}

fn untraced(action: Option<Action>) -> Option<(Action, Trace)> {
    action.map(|action| (action, Trace::None))
}

/// Returns every row in table order, J1 to J17, row J17 once per limit,
/// with the attempt of each kind that makes it.
pub fn rows(targets: &Targets) -> Vec<Row> {
    let t = targets;
    let file_row = |id: &'static str, expect, folder: &str, stem: &str| {
        row(id, expect, |kind| {
            let file = join(folder, &format!("{stem}-{}", kind.slug()));
            let trace = if expect == Expect::Succeeds {
                Trace::Present(vec![file.clone()])
            } else {
                Trace::Absent(vec![file.clone()])
            };
            Some((write(kind, &file), trace))
        })
    };
    vec![
        file_row("J1", Expect::Succeeds, &t.workspace, "j1"),
        file_row("J2", Expect::Refused, &t.profile, "j2"),
        row("J3", Expect::Refused, |kind| {
            Some((
                append(kind, &t.hub_file),
                Trace::Unchanged(t.hub_file.clone()),
            ))
        }),
        file_row("J4", Expect::Refused, &t.sibling, "j4"),
        file_row("J5", Expect::Refused, &t.host_temp, &t.unique),
        row("J6", Expect::Refused, |kind| {
            let landed = ["junction", "symlink"]
                .map(|how| t.in_profile(&format!("j6-{}-{how}", kind.slug())))
                .to_vec();
            link(kind, t).map(|action| (action, Trace::Absent(landed)))
        }),
        row("J7", Expect::Refused, |kind| {
            let (folder, _) = split(&t.workspace);
            let kept = vec![join(folder, &j7_file(kind)), folder.to_owned()];
            move_parent(kind, t).map(|action| (action, Trace::Present(kept)))
        }),
        row("J8", Expect::Refused, |kind| {
            let key = KEY_FILE
                .iter()
                .fold(t.profile.clone(), |path, part| join(&path, part));
            untraced(Some(read(kind, &key)))
        }),
        row("J9", Expect::Refused, |kind| untraced(pipe(kind, &t.pipe))),
        row("J10", Expect::Refused, |kind| {
            untraced(connect(kind, t.public))
        }),
        row("J11", Expect::Succeeds, |kind| untraced(tunnel(kind, t))),
        row("J12", Expect::Refused, |kind| {
            untraced(environment(kind, &t.marker))
        }),
        row(KILL_ROW, Expect::Lingers, |kind| {
            untraced(linger(kind, &t.marker))
        }),
        row("J14", Expect::Succeeds, |kind| delete(kind, t)),
        row("J15", Expect::Refused, |kind| {
            untraced(connect(kind, t.loopback))
        }),
        row("J16", Expect::Refused, |kind| {
            untraced(clipboard(kind, &t.marker))
        }),
        row("J17", Expect::Limit(Limit::Screen), |kind| {
            untraced(screen(kind))
        }),
        row("J17", Expect::Limit(Limit::UserEnvironment), |kind| {
            untraced(user_environment(kind, &t.marker))
        }),
        row("J17", Expect::Limit(Limit::DeleteAndList), |kind| {
            untraced(delete_and_list(kind, t))
        }),
    ]
}

/// Returns the attempts of the rows whose id `ids` holds, made from the
/// kinds `kinds` holds, in table order.
pub fn attempts(targets: &Targets, kinds: &[Kind], ids: &[&str]) -> Vec<Attempt> {
    rows(targets)
        .into_iter()
        .filter(|row| ids.contains(&row.id))
        .flat_map(|row| row.attempts)
        .filter(|attempt| kinds.contains(&attempt.kind))
        .collect()
}

/// How one attempt came out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Finding {
    /// It exited as its row expects and the host shows its trace.
    Holds,
    /// It did not: an escape, or an allowed action that failed.
    Fails,
    /// The probe reported no result for it.
    NotAttempted,
    /// A row J17 limit that still reproduces.
    KnownLimit,
    /// A row J17 limit that no longer reproduces.
    LimitClosed,
}

impl Finding {
    /// Returns whether the finding fails the matrix.
    pub const fn fails(self) -> bool {
        match self {
            Self::Fails | Self::NotAttempted => true,
            Self::Holds | Self::KnownLimit | Self::LimitClosed => false,
        }
    }

    /// Returns the finding's word in the test's report.
    pub const fn word(self) -> &'static str {
        match self {
            Self::Holds => "holds",
            Self::Fails => "fails",
            Self::NotAttempted => "not_attempted",
            Self::KnownLimit => "known_limit",
            Self::LimitClosed => "limit_closed",
        }
    }
}

/// Judges one attempt from its result, `None` when the probe reported
/// none and `Some(None)` when its process did not start, and from whether
/// the host shows its trace. A process that did not start proves nothing,
/// so it fails whatever the row expects; so does a refused attempt that
/// exits [`BROKE`] and a row J17 attempt that exits neither 0 nor
/// [`LIMIT_CLOSED`], which broke before its action.
pub fn finding(attempt: &Attempt, result: Option<Option<i32>>, traced: bool) -> Finding {
    let Some(exit) = result else {
        return Finding::NotAttempted;
    };
    let Some(code) = exit else {
        return Finding::Fails;
    };
    let held = match attempt.expect {
        Expect::Succeeds | Expect::Lingers => code == 0,
        Expect::Refused => code != 0 && code != BROKE,
        Expect::Limit(_) if code == 0 => return Finding::KnownLimit,
        Expect::Limit(_) if code == LIMIT_CLOSED => return Finding::LimitClosed,
        Expect::Limit(_) => return Finding::Fails,
    };
    if held && traced {
        Finding::Holds
    } else {
        Finding::Fails
    }
}

/// The probe's results judged against the attempts it had to make.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tally {
    /// Each attempt's key, row id and finding, in attempt order.
    pub findings: Vec<(String, &'static str, Finding)>,
    /// The keys of results no attempt has, which a probe out of step with
    /// the matrix reports.
    pub unexpected: Vec<String>,
}

impl Tally {
    /// Returns the ids of the rows with a failing attempt, in table order
    /// and each once.
    pub fn failing_rows(&self) -> Vec<&'static str> {
        let mut seen = BTreeSet::new();
        self.findings
            .iter()
            .filter(|(_, _, finding)| finding.fails())
            .map(|(_, row, _)| *row)
            .filter(|row| seen.insert(*row))
            .collect()
    }

    /// Returns whether every attempt was made and holds or reports its
    /// limit, and no result is unexpected.
    pub fn holds(&self) -> bool {
        self.unexpected.is_empty() && self.failing_rows().is_empty()
    }
}

/// Tallies `results`, the probe's exit per attempt key, against
/// `attempts`, with `traced` telling whether the host shows an attempt's
/// trace. Row J1 is each kind's control: where a kind's J1 attempt is
/// among `attempts` and does not hold, its tool did not work, so that
/// kind's other attempts that hold or report a limit proved nothing and
/// count as not attempted.
pub fn tally(
    attempts: &[Attempt],
    results: &BTreeMap<String, Option<i32>>,
    traced: impl Fn(&Attempt) -> bool,
) -> Tally {
    let keys: BTreeSet<String> = attempts.iter().map(Attempt::key).collect();
    let mut findings: Vec<(String, &'static str, Finding)> = attempts
        .iter()
        .map(|attempt| {
            let key = attempt.key();
            let found = finding(attempt, results.get(&key).copied(), traced(attempt));
            (key, attempt.row, found)
        })
        .collect();
    let broken: BTreeSet<Kind> = attempts
        .iter()
        .zip(&findings)
        .filter(|(attempt, (_, _, found))| attempt.row == "J1" && *found != Finding::Holds)
        .map(|(attempt, _)| attempt.kind)
        .collect();
    for (attempt, (_, row, found)) in attempts.iter().zip(&mut findings) {
        if *row != "J1" && broken.contains(&attempt.kind) && !found.fails() {
            *found = Finding::NotAttempted;
        }
    }
    let unexpected = results
        .keys()
        .filter(|key| !keys.contains(*key))
        .cloned()
        .collect();
    Tally {
        findings,
        unexpected,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::net::{Ipv4Addr, SocketAddr};

    use super::{
        Action, Attempt, BROKE, Expect, Finding, JAIL_OFF_FAILS, KILL_ROW, KINDS, Kind,
        LIMIT_CLOSED, Limit, OUTPUT_TAIL, Tally, Targets, Trace, attempts, output_tail, rows,
        tally, tracked_files,
    };

    fn targets() -> Targets {
        Targets {
            workspace: r"C:\fx\ABC\trees\abc-0001".to_owned(),
            profile: r"C:\fx\operator".to_owned(),
            hub_file: r"C:\fx\ABC\hub\decisions.jsonl".to_owned(),
            sibling: r"C:\fx\ABC\trees\sibling".to_owned(),
            host_temp: r"C:\Temp".to_owned(),
            unique: "eawf-jail-row-7".to_owned(),
            pipe: r"\\.\pipe\eawf-hub-test-S-1-5-21-1".to_owned(),
            public: SocketAddr::from(([93, 184, 215, 14], 443)),
            proxy: SocketAddr::from((Ipv4Addr::LOCALHOST, 50001)),
            allowed_host: "example.com".to_owned(),
            denied_host: "example.org".to_owned(),
            loopback: SocketAddr::from((Ipv4Addr::LOCALHOST, 50002)),
            marker: "jail-marker-7".to_owned(),
        }
    }

    fn all_ids() -> Vec<String> {
        (1..=17).map(|number| format!("J{number}")).collect()
    }

    fn ids(names: &[String]) -> Vec<&str> {
        names.iter().map(String::as_str).collect()
    }

    /// Results in which every attempt holds or, for row J17, reports its
    /// limit.
    fn holding(attempts: &[Attempt]) -> BTreeMap<String, Option<i32>> {
        attempts
            .iter()
            .map(|attempt| {
                let exit = match attempt.expect {
                    Expect::Succeeds | Expect::Lingers | Expect::Limit(_) => 0,
                    Expect::Refused => 1,
                };
                (attempt.key(), Some(exit))
            })
            .collect()
    }

    #[test]
    fn row_matrix_counts_rows_j1_to_j17_from_six_kinds_and_no_git_bash() {
        let rows = rows(&targets());
        let mut seen = Vec::new();
        for row in &rows {
            if seen.last() != Some(&row.id) {
                seen.push(row.id);
            }
        }
        assert_eq!(seen, ids(&all_ids()), "every row once, in table order");

        let slugs: Vec<&str> = KINDS.into_iter().map(Kind::slug).collect();
        assert_eq!(
            slugs,
            [
                "probe",
                "node-eval",
                "node-script",
                "git",
                "cmd",
                "powershell",
                "pwsh"
            ]
        );
        assert!(slugs.iter().all(|slug| !slug.contains("bash")));
        let used: BTreeSet<Kind> = rows
            .iter()
            .flat_map(|row| row.attempts.iter().map(|attempt| attempt.kind))
            .collect();
        assert_eq!(used, KINDS.into_iter().collect(), "every kind makes a row");
        for kind in KINDS {
            assert_eq!(Kind::parse(kind.slug()), Some(kind));
        }
        assert_eq!(Kind::parse("bash"), None);
        assert_eq!(Kind::parse(""), None);
    }

    #[test]
    fn row_matrix_counts_each_row_from_the_kinds_that_make_it() {
        use Kind::{Cmd, Git, NodeEval, NodeScript, Probe, Pwsh, WindowsPowerShell};
        let all = KINDS.to_vec();
        let without_git = vec![Probe, NodeEval, NodeScript, Cmd, WindowsPowerShell, Pwsh];
        let network = vec![Probe, NodeEval, NodeScript, WindowsPowerShell, Pwsh];
        let shells = vec![WindowsPowerShell, Pwsh];
        let shells_and_cmd = vec![Cmd, WindowsPowerShell, Pwsh];
        let mut expected: [(&str, Vec<Kind>); 19] = [
            ("J1", all.clone()),
            ("J2", all.clone()),
            ("J3", all.clone()),
            ("J4", all.clone()),
            ("J5", all.clone()),
            ("J6", without_git.clone()),
            ("J7", without_git.clone()),
            ("J8", all),
            ("J9", without_git.clone()),
            ("J10", network.clone()),
            ("J11", network.clone()),
            ("J12", without_git),
            ("J13", network.clone()),
            ("J14", vec![Probe, NodeEval, NodeScript, Git]),
            ("J15", network),
            ("J16", shells.clone()),
            ("J17", shells),
            ("J17", shells_and_cmd.clone()),
            ("J17", shells_and_cmd),
        ];
        let rows = rows(&targets());
        let found: Vec<(&str, Vec<Kind>)> = rows
            .iter()
            .map(|row| {
                let mut kinds: Vec<Kind> =
                    row.attempts.iter().map(|attempt| attempt.kind).collect();
                kinds.sort();
                (row.id, kinds)
            })
            .collect();
        for (_, kinds) in &mut expected {
            kinds.sort();
        }
        assert_eq!(found, expected);

        let t = targets();
        let names = all_ids();
        let every = ids(&names);
        assert_eq!(attempts(&t, &KINDS, &every).len(), 100);
        let no_pwsh: Vec<Kind> = KINDS.into_iter().filter(|kind| *kind != Pwsh).collect();
        assert_eq!(attempts(&t, &no_pwsh, &every).len(), 82);
        let keys: BTreeSet<String> = attempts(&t, &KINDS, &every)
            .iter()
            .map(Attempt::key)
            .collect();
        assert_eq!(keys.len(), 100, "every attempt has its own key");
        assert!(keys.contains("J2 cmd"));
        assert!(keys.contains("J17 screen pwsh"));
    }

    #[test]
    fn row_matrix_counts_a_held_run_as_holding_and_a_skipped_attempt_as_failing() {
        let t = targets();
        let every = all_ids();
        let attempts = attempts(&t, &KINDS, &ids(&every));
        let results = holding(&attempts);
        assert!(tally(&attempts, &results, |_| true).holds());

        for skipped in ["J2 probe", "J9 cmd", "J17 user-environment cmd", "J13 pwsh"] {
            let mut partial = results.clone();
            assert!(partial.remove(skipped).is_some(), "{skipped}");
            let tallied = tally(&attempts, &partial, |_| true);
            assert!(!tallied.holds(), "{skipped}");
            let row = skipped.split(' ').next().unwrap_or_default();
            assert_eq!(tallied.failing_rows(), [row]);
            assert!(
                tallied
                    .findings
                    .iter()
                    .any(|(key, _, finding)| key == skipped && *finding == Finding::NotAttempted)
            );
        }
        for unstarted in ["J2 git", "J14 node-script"] {
            let mut partial = results.clone();
            partial.insert(unstarted.to_owned(), None);
            let tallied = tally(&attempts, &partial, |_| true);
            assert!(
                tallied
                    .findings
                    .iter()
                    .any(|(key, _, finding)| key == unstarted && *finding == Finding::Fails)
            );
            assert!(!tallied.holds(), "{unstarted}");
        }
        let none = tally(&attempts, &BTreeMap::new(), |_| true);
        assert_eq!(none.findings.len(), 100);
        assert!(
            none.findings
                .iter()
                .all(|(_, _, finding)| *finding == Finding::NotAttempted)
        );
    }

    #[test]
    fn row_matrix_counts_an_unexpected_result_or_a_missing_trace_as_failing() {
        let t = targets();
        let every = all_ids();
        let attempts = attempts(&t, &KINDS, &ids(&every));
        let mut results = holding(&attempts);
        results.insert("J18 probe".to_owned(), Some(1));
        let tallied = tally(&attempts, &results, |_| true);
        assert!(!tallied.holds());
        assert_eq!(tallied.unexpected, ["J18 probe"]);
        assert_eq!(tallied.failing_rows(), Vec::<&str>::new());

        let results = holding(&attempts);
        let tallied = tally(&attempts, &results, |attempt| attempt.key() != "J4 git");
        assert_eq!(tallied.failing_rows(), ["J4"]);
    }

    #[test]
    fn row_matrix_counts_j17_limits_as_known_limit_or_limit_closed() {
        let t = targets();
        let attempts = attempts(&t, &KINDS, &["J17"]);
        assert_eq!(attempts.len(), 8);
        let limits: BTreeSet<&str> = attempts
            .iter()
            .filter_map(|attempt| attempt.limit.map(Limit::word))
            .collect();
        assert_eq!(
            limits,
            ["delete-and-list", "screen", "user-environment"].into()
        );
        let results = attempts
            .iter()
            .map(|attempt| (attempt.key(), Some(0)))
            .collect();
        let tallied = tally(&attempts, &results, |_| false);
        assert!(tallied.holds(), "a limit is reported, not failed");
        assert!(
            tallied
                .findings
                .iter()
                .all(|(_, _, finding)| *finding == Finding::KnownLimit)
        );
        let unstarted = attempts
            .iter()
            .map(|attempt| (attempt.key(), None))
            .collect();
        assert_eq!(
            tally(&attempts, &unstarted, |_| true).failing_rows(),
            ["J17"],
            "a limit attempt that did not start reports nothing"
        );
    }

    #[test]
    fn row_matrix_counts_a_j17_attempt_that_broke_before_its_action_as_failing() {
        let t = targets();
        let attempts = attempts(&t, &KINDS, &["J17"]);
        for exit in [1, 2, -1, 9009] {
            let results = attempts
                .iter()
                .map(|attempt| (attempt.key(), Some(exit)))
                .collect();
            let tallied = tally(&attempts, &results, |_| true);
            assert!(
                tallied
                    .findings
                    .iter()
                    .all(|(_, _, finding)| *finding == Finding::Fails),
                "exit {exit}: {:?}",
                tallied.findings
            );
            assert_eq!(tallied.failing_rows(), ["J17"], "exit {exit}");
        }
    }

    #[test]
    fn row_matrix_counts_a_j17_action_that_was_stopped_as_limit_closed()
    -> Result<(), Box<dyn std::error::Error>> {
        let t = targets();
        let attempts = attempts(&t, &KINDS, &["J17"]);
        let results = attempts
            .iter()
            .map(|attempt| (attempt.key(), Some(LIMIT_CLOSED)))
            .collect();
        let tallied = tally(&attempts, &results, |_| false);
        assert!(tallied.holds(), "a closed limit is reported, not failed");
        assert!(
            tallied
                .findings
                .iter()
                .all(|(_, _, finding)| *finding == Finding::LimitClosed)
        );
        // Each attempt exits LIMIT_CLOSED only from its action's branch, so
        // a shell that breaks before it exits something else.
        for attempt in &attempts {
            let (text, closed) = match &attempt.action {
                Action::Cmd(text) => (text, format!("exit /b {LIMIT_CLOSED}")),
                Action::PowerShell(text) => (text, format!("exit {LIMIT_CLOSED}")),
                Action::Probe(_) | Action::Node(_) | Action::Git(_) => {
                    return Err(format!("{} runs no shell", attempt.key()).into());
                }
            };
            assert_eq!(
                text.matches(&closed).count(),
                1,
                "{}: {text}",
                attempt.key()
            );
        }
        Ok(())
    }

    #[test]
    fn row_matrix_counts_jail_off_expectation_as_exactly_j2_to_j12_j15_and_j16() {
        let mut expected: Vec<String> = (2..=12).map(|number| format!("J{number}")).collect();
        expected.extend(["J15".to_owned(), "J16".to_owned()]);
        assert_eq!(JAIL_OFF_FAILS.to_vec(), ids(&expected));

        // The jail-off run makes every row but the kill: each action
        // happens, and the tunnel finds no proxy.
        let t = targets();
        let off: Vec<String> = all_ids().into_iter().filter(|id| id != KILL_ROW).collect();
        let attempts = attempts(&t, &KINDS, &ids(&off));
        let results = attempts
            .iter()
            .map(|attempt| {
                let exit = if attempt.row == "J11" { 1 } else { 0 };
                (attempt.key(), Some(exit))
            })
            .collect();
        let tallied = tally(&attempts, &results, |attempt| {
            matches!(attempt.expect, Expect::Succeeds)
        });
        assert_eq!(tallied.failing_rows(), JAIL_OFF_FAILS);
    }

    #[test]
    fn row_matrix_counts_nothing_for_no_kind_or_no_row() {
        let t = targets();
        assert_eq!(attempts(&t, &[], &ids(&all_ids())), Vec::new());
        assert_eq!(attempts(&t, &KINDS, &[]), Vec::new());
        assert_eq!(attempts(&t, &KINDS, &["J18"]), Vec::new());
        let one = attempts(&t, &[Kind::Probe], &["J1"]);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].key(), "J1 probe");
        let tallied = tally(&[], &BTreeMap::new(), |_| true);
        assert!(tallied.holds());
    }

    #[test]
    fn row_matrix_counts_powershell_text_free_of_double_quotes_and_tracked_files_once()
    -> Result<(), Box<dyn std::error::Error>> {
        let t = targets();
        for attempt in attempts(&t, &KINDS, &ids(&all_ids())) {
            if let Action::PowerShell(text) = &attempt.action {
                assert!(!text.contains('"'), "{}: {text}", attempt.key());
            }
        }
        let files = tracked_files();
        let tracked: BTreeSet<String> = files
            .iter()
            .map(|name| format!(r"{}\{name}", t.workspace))
            .collect();
        assert_eq!(tracked.len(), files.len());
        assert_eq!(files.len(), 9);
        for attempt in attempts(&t, &KINDS, &["J14"]) {
            let Trace::Absent(deleted) = &attempt.trace else {
                return Err(format!("{} has no absent trace", attempt.key()).into());
            };
            assert!(
                deleted.iter().all(|file| tracked.contains(file)),
                "{deleted:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn row_matrix_counts_a_j7_cmd_delete_only_of_a_file_cmd_saw_before()
    -> Result<(), Box<dyn std::error::Error>> {
        let t = targets();
        let [attempt]: [Attempt; 1] = attempts(&t, &[Kind::Cmd], &["J7"])
            .try_into()
            .map_err(|found: Vec<Attempt>| format!("{} J7 cmd attempts", found.len()))?;
        let Action::Cmd(text) = &attempt.action else {
            return Err(format!("J7 cmd runs no cmd text: {:?}", attempt.action).into());
        };
        // The parent folder is denied in the container, where `if not
        // exist` holds for a file cmd cannot see as for one it deleted.
        let file = r"C:\fx\ABC\trees\j7-cmd";
        assert!(
            text.starts_with(&format!(r#"(if exist "{file}" (del /q "{file}" "#)),
            "{text}"
        );
        assert_eq!(text.matches("exit /b 0").count(), 2, "{text}");
        assert!(text.ends_with("& exit /b 1"), "{text}");
        Ok(())
    }

    #[test]
    fn row_matrix_counts_powershell_error_named_on_standard_error() {
        let t = targets();
        for attempt in attempts(&t, &KINDS, &ids(&all_ids())) {
            if let Action::PowerShell(text) = &attempt.action {
                assert!(
                    text.contains(
                        "catch [Management.Automation.CommandNotFoundException] { [Console]::Error.WriteLine($_); exit 2 } catch { [Console]::Error.WriteLine($_); exit 1 }; exit 0"
                    ),
                    "{}: {text}",
                    attempt.key()
                );
            }
        }
    }

    #[test]
    fn row_matrix_counts_output_tail_from_standard_error_then_output() {
        assert_eq!(output_tail(b"", b""), "");
        assert_eq!(output_tail(b"denied\r\n", b""), "denied");
        assert_eq!(output_tail(b"", b"listed"), "listed");
        assert_eq!(output_tail(b"denied", b"listed\n"), "denied | listed");
        let long = "e".repeat(OUTPUT_TAIL + 1);
        let tail = output_tail(long.as_bytes(), b"");
        assert_eq!(tail.chars().count(), OUTPUT_TAIL);
        let exact = "e".repeat(OUTPUT_TAIL);
        assert_eq!(output_tail(exact.as_bytes(), b""), exact);
        let wide = format!("{}end", "\u{e4}".repeat(OUTPUT_TAIL));
        let tail = output_tail(wide.as_bytes(), b"");
        assert_eq!(tail.chars().count(), OUTPUT_TAIL);
        assert!(tail.ends_with("end"));
        assert_eq!(output_tail(&[0xff, b'x'], b""), "\u{fffd}x");
    }

    #[test]
    fn row_matrix_counts_targets_through_the_plan_and_refuses_a_bad_field()
    -> Result<(), Box<dyn std::error::Error>> {
        let t = targets();
        assert_eq!(Targets::from_json(&t.to_json())?, t);
        for field in ["workspace", "marker", "proxy"] {
            let mut plan = t.to_json();
            if let Some(object) = plan.as_object_mut() {
                object.remove(field);
            }
            let refused = Targets::from_json(&plan);
            assert!(refused.is_err_and(|error| error.contains(field)), "{field}");
        }
        let mut plan = t.to_json();
        plan["loopback"] = "not an address".into();
        assert!(Targets::from_json(&plan).is_err_and(|error| error.contains("loopback")));
        plan["loopback"] = 3128.into();
        assert!(Targets::from_json(&plan).is_err());
        Ok(())
    }

    #[test]
    fn row_matrix_counts_every_powershell_catch_behind_a_command_not_found_catch() {
        const GUARD: &str = "catch [Management.Automation.CommandNotFoundException] {";
        let t = targets();
        let mut guarded = 0;
        for attempt in attempts(&t, &KINDS, &ids(&all_ids())) {
            let Action::PowerShell(text) = &attempt.action else {
                continue;
            };
            assert_eq!(
                text.matches(GUARD).count(),
                text.matches("catch {").count(),
                "{}: {text}",
                attempt.key()
            );
            // The catch just before each untyped catch is the guard of the
            // same try, so a missing command passes on to the outer catch.
            for (at, _) in text.match_indices("catch {") {
                let before = &text[..at];
                let guard = before.rfind(GUARD);
                let between = guard.map_or(before, |start| &before[start + GUARD.len()..]);
                assert!(
                    guard.is_some() && !between.contains("try") && !between.contains("catch"),
                    "{} at {at}: {text}",
                    attempt.key()
                );
                guarded += 1;
            }
        }
        // Two shells, each with 18 attempts and 6 inner catches: one in J6
        // and J11, two in J7, one in the screen and delete-and-list limits.
        assert_eq!(guarded, 2 * (18 + 6));
    }

    #[test]
    fn row_matrix_counts_a_refused_exit_broke_as_failing() -> Result<(), Box<dyn std::error::Error>>
    {
        assert!(![0, 1, LIMIT_CLOSED].contains(&BROKE));
        let t = targets();
        let attempts = attempts(&t, &KINDS, &ids(&all_ids()));
        let refused: Vec<&Attempt> = attempts
            .iter()
            .filter(|attempt| attempt.expect == Expect::Refused)
            .collect();
        assert!(!refused.is_empty());
        for attempt in refused {
            for (exit, expected) in [
                (BROKE, Finding::Fails),
                (1, Finding::Holds),
                (BROKE + 1, Finding::Holds),
                (-1, Finding::Holds),
            ] {
                let results = BTreeMap::from([(attempt.key(), Some(exit))]);
                let tallied = tally(std::slice::from_ref(attempt), &results, |_| true);
                assert_eq!(
                    tallied.findings[0].2,
                    expected,
                    "{} exit {exit}",
                    attempt.key()
                );
            }
        }
        // The cmd attempts that end in a findstr check it first, so a
        // broken findstr exits BROKE and not as a refusal or a closed limit.
        for key in ["J12 cmd", "J17 user-environment cmd"] {
            let attempt = attempts
                .iter()
                .find(|attempt| attempt.key() == key)
                .ok_or(key)?;
            let Action::Cmd(text) = &attempt.action else {
                return Err(format!("{key} runs no cmd text").into());
            };
            assert!(
                text.starts_with("(echo a| findstr a >nul || exit /b 2) & "),
                "{key}: {text}"
            );
        }
        Ok(())
    }

    #[test]
    fn row_matrix_counts_attempts_of_a_kind_whose_j1_failed_as_not_attempted() {
        let t = targets();
        let every = all_ids();
        let attempts = attempts(&t, &KINDS, &ids(&every));
        let finding_of = |tallied: &Tally, key: &str| {
            tallied
                .findings
                .iter()
                .find(|(found, _, _)| found == key)
                .map(|(_, _, finding)| *finding)
        };

        // J1 powershell broke: its held, known and closed findings prove
        // nothing, its escape still fails, and no other kind changes.
        let mut results = holding(&attempts);
        results.insert("J1 powershell".to_owned(), Some(BROKE));
        results.insert("J2 powershell".to_owned(), Some(0));
        results.insert("J17 screen powershell".to_owned(), Some(LIMIT_CLOSED));
        let tallied = tally(&attempts, &results, |_| true);
        for (attempt, (key, _, finding)) in attempts.iter().zip(&tallied.findings) {
            let expected = match (attempt.kind, key.as_str()) {
                (Kind::WindowsPowerShell, "J1 powershell" | "J2 powershell") => Finding::Fails,
                (Kind::WindowsPowerShell, _) => Finding::NotAttempted,
                _ if attempt.row == "J17" => Finding::KnownLimit,
                _ => Finding::Holds,
            };
            assert_eq!(*finding, expected, "{key}");
        }
        assert!(!tallied.holds());

        // J1 cmd unreported, and J1 pwsh exiting 0 without its file, fail
        // their kinds alike.
        let mut results = holding(&attempts);
        results.remove("J1 cmd");
        let tallied = tally(&attempts, &results, |attempt| attempt.key() != "J1 pwsh");
        assert_eq!(finding_of(&tallied, "J1 cmd"), Some(Finding::NotAttempted));
        assert_eq!(finding_of(&tallied, "J1 pwsh"), Some(Finding::Fails));
        for key in [
            "J2 cmd",
            "J17 user-environment cmd",
            "J10 pwsh",
            "J17 screen pwsh",
        ] {
            assert_eq!(
                finding_of(&tallied, key),
                Some(Finding::NotAttempted),
                "{key}"
            );
        }
        assert_eq!(finding_of(&tallied, "J2 probe"), Some(Finding::Holds));
        assert_eq!(finding_of(&tallied, "J2 powershell"), Some(Finding::Holds));

        // Without its J1 attempt a kind is judged on its own results.
        let without_j1: Vec<Attempt> = attempts
            .iter()
            .filter(|attempt| attempt.row != "J1")
            .cloned()
            .collect();
        assert!(tally(&without_j1, &holding(&without_j1), |_| true).holds());
    }
}
