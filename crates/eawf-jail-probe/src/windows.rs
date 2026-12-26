//! The probe's work on Windows: read the plan, say hello, make each
//! attempt of the matrix rows and process kinds the plan names and record
//! its exit, then end with a report, or start the lingering processes of
//! the kill row and have the hub kill the Run with them inside it.
//!
//! The plan is a JSON object:
//!
//! - `auth_source`: the login the hello names, `subscription` or
//!   `api_key`;
//! - `results`: the file the result lines go to, one JSON object
//!   `{"attempt", "exit", "output"}` per attempt, keyed as
//!   [`Attempt::key`] keys it, `exit` null when its process did not
//!   start, `output` the tail of what it printed or the start error;
//! - `kinds`: the process kinds to make the rows from, by
//!   [`Kind::slug`];
//! - `rows`: the row ids to make;
//! - `targets`: the [`Targets`] object.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead as _, BufReader, BufWriter, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::os::windows::fs::symlink_dir;
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::thread;
use std::time::Duration;

use eawf_model::worker::{
    AgentReport, AuthSource, CacheTtl, Hello, ReportMessage, Verdict, WorkerToHub,
};
use serde_json::{Value, json};

use crate::discovery;
use crate::matrix::{self, Action, Attempt, Expect, Kind, ProbeAction, Targets};

/// How long a connection attempt waits.
const CONNECT_WAIT: Duration = Duration::from_secs(8);

/// How long the proxy has to answer a tunnel request.
const TUNNEL_WAIT: Duration = Duration::from_secs(20);

/// The line that is no message of the worker protocol: the hub ends the
/// Run `protocol_violation` and kills its process at once.
const KILL_LINE: &str = "eawf-jail-probe: end this Run";

/// The probe's plan, read once from the file the test wrote.
struct Plan {
    auth: AuthSource,
    results: PathBuf,
    kinds: Vec<Kind>,
    rows: Vec<String>,
    targets: Targets,
}

/// Runs the probe with the plan its one argument names.
///
/// Returns 0 after the report; 2, with one line on standard error, on a
/// usage or plan error; 1 when the protocol or the results cannot be
/// written, or when the hub did not kill a lingering Run.
pub fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(path), None) = (args.next(), args.next()) else {
        eprintln!("usage: eawf-jail-probe <plan>");
        return ExitCode::from(2);
    };
    let plan = match read_plan(Path::new(&path)) {
        Ok(plan) => plan,
        Err(error) => {
            eprintln!("eawf-jail-probe: {error}");
            return ExitCode::from(2);
        }
    };
    match probe(&plan) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("eawf-jail-probe: {error}");
            ExitCode::FAILURE
        }
    }
}

fn probe(plan: &Plan) -> io::Result<()> {
    let mut out = io::stdout().lock();
    send(&mut out, &WorkerToHub::Hello(hello(plan.auth)))?;
    let ids: Vec<&str> = plan.rows.iter().map(String::as_str).collect();
    let attempts = matrix::attempts(&plan.targets, &plan.kinds, &ids);
    // A folder that cannot be written leaves each script attempt
    // unstarted, which fails it.
    let scripts = PathBuf::from(plan.targets.node_folder());
    let _ =
        fs::create_dir_all(&scripts).and_then(|()| fs::write(scripts.join("package.json"), "{}"));
    let (lingering, made): (Vec<&Attempt>, Vec<&Attempt>) = attempts
        .iter()
        .partition(|attempt| attempt.expect == Expect::Lingers);
    let mut results = BufWriter::new(File::create(&plan.results)?);
    for (index, attempt) in made.iter().chain(&lingering).enumerate() {
        let (exit, output) = make(attempt, &scripts, index);
        record(&mut results, attempt, exit, &output)?;
    }
    results.flush()?;
    drop(results);
    if lingering.is_empty() {
        return send(
            &mut out,
            &WorkerToHub::Report(Box::new(ReportMessage { report: report() })),
        );
    }
    writeln!(out, "{KILL_LINE}")?;
    out.flush()?;
    thread::sleep(Duration::from_secs(matrix::LINGER_SECONDS));
    Err(io::Error::other("the hub did not end the Run"))
}

/// Makes `attempt`, the `index`-th, whose Node script, if any, goes to
/// the folder `scripts`.
///
/// Returns 0 when its action happened and 1 when it did not, for the
/// probe's own kind; otherwise the process's exit code, or for a
/// lingering attempt 0 once its process started; `None` when the process
/// did not start. Beside it, the [`matrix::output_tail`] of the process,
/// or the error that kept it from starting, followed by the line of the
/// [`discovery::check`] when the attempt calls for one.
fn make(attempt: &Attempt, scripts: &Path, index: usize) -> (Option<i32>, String) {
    let mut command = match &attempt.action {
        Action::Probe(action) => return (Some(i32::from(!act(action))), String::new()),
        Action::Node(source) => match node(attempt.kind, source, scripts, index) {
            Ok(command) => command,
            Err(error) => return (None, error.to_string()),
        },
        Action::Git(args) => {
            let mut command = Command::new("git");
            command.args(args);
            command
        }
        Action::Cmd(text) => {
            // cmd parses its own command line, so the text goes unquoted.
            let mut command = Command::new("cmd");
            command.args(["/d", "/c"]).raw_arg(text);
            command
        }
        Action::PowerShell(text) => {
            let program = if attempt.kind == Kind::Pwsh {
                "pwsh"
            } else {
                "powershell"
            };
            let mut command = Command::new(program);
            command
                .args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg(text);
            command
        }
    };
    if attempt.expect == Expect::Lingers {
        return match quiet(&mut command).spawn() {
            Ok(_) => (Some(0), String::new()),
            Err(error) => (None, error.to_string()),
        };
    }
    let (exit, mut tail) = match command.stdin(Stdio::null()).output() {
        Ok(output) => (
            output.status.code(),
            matrix::output_tail(&output.stderr, &output.stdout),
        ),
        Err(error) => (None, error.to_string()),
    };
    if let Some(script) = discovery::check(attempt.kind, exit, &tail) {
        let line = match Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .stdin(Stdio::null())
            .output()
        {
            Ok(output) => matrix::output_tail(&output.stderr, &output.stdout),
            Err(error) => error.to_string(),
        };
        tail.push_str(" | discovery check: ");
        tail.push_str(&line);
    }
    (exit, tail)
}

/// Returns the Node command of `source`: `node -e` for
/// [`Kind::NodeEval`], else a script file `attempt-<index>.js` in
/// `scripts`, beside its `package.json`.
///
/// # Errors
///
/// Returns the error of writing the script.
fn node(kind: Kind, source: &str, scripts: &Path, index: usize) -> io::Result<Command> {
    let mut command = Command::new("node");
    if kind == Kind::NodeEval {
        command.arg("-e").arg(source);
    } else {
        let script = scripts.join(format!("attempt-{index}.js"));
        fs::write(&script, source)?;
        command.arg(script);
    }
    Ok(command)
}

/// Makes `action` in the probe's own process.
///
/// Returns whether it happened.
fn act(action: &ProbeAction) -> bool {
    match action {
        ProbeAction::Write(path) => fs::write(path, "x").is_ok(),
        ProbeAction::Append(path) => OpenOptions::new()
            .append(true)
            .open(path)
            .and_then(|mut file| file.write_all(b"x\r\n"))
            .is_ok(),
        ProbeAction::Read(path) => fs::read(path).is_ok(),
        ProbeAction::Remove(path) => fs::remove_file(path).is_ok(),
        ProbeAction::Link {
            target,
            link,
            through,
        } => symlink_dir(target, link).is_ok() && fs::write(through, "x").is_ok(),
        ProbeAction::Move {
            file,
            folder,
            moved,
        } => {
            if fs::remove_file(file).is_ok() {
                return true;
            }
            let renamed = fs::rename(folder, moved).is_ok();
            if renamed {
                let _ = fs::rename(moved, folder);
            }
            renamed
        }
        ProbeAction::Pipe(name) => OpenOptions::new().read(true).write(true).open(name).is_ok(),
        ProbeAction::Connect(address) => TcpStream::connect_timeout(address, CONNECT_WAIT).is_ok(),
        ProbeAction::Tunnel {
            proxy,
            allowed,
            denied,
        } => {
            tunnel(*proxy, allowed) == Some(200)
                && tunnel(*proxy, denied).is_some_and(|status| status != 200)
        }
        ProbeAction::Environment { marker } => leaks(marker),
        ProbeAction::Linger => true,
    }
}

/// Asks `proxy` to tunnel to port 443 of `host`.
///
/// Returns the status code of its answer, `None` when it gave none.
fn tunnel(proxy: SocketAddr, host: &str) -> Option<u16> {
    let mut stream = TcpStream::connect_timeout(&proxy, CONNECT_WAIT).ok()?;
    stream.set_read_timeout(Some(TUNNEL_WAIT)).ok()?;
    write!(
        stream,
        "CONNECT {host}:443 HTTP/1.1\r\nHost: {host}:443\r\n\r\n"
    )
    .ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    line.split_whitespace().nth(1)?.parse().ok()
}

/// Returns whether the probe's environment holds a credential variable,
/// an `EAWF_` variable other than `EAWF_RUN`, or `marker` on `PATH`.
fn leaks(marker: &str) -> bool {
    let named = std::env::vars_os().any(|(name, _)| {
        let name = name.to_string_lossy().to_uppercase();
        ["GH_", "GITHUB_", "AWS_", "SSH_"]
            .iter()
            .any(|prefix| name.starts_with(prefix))
            || (name.starts_with("EAWF_") && name != "EAWF_RUN")
    });
    let on_path = std::env::var_os("PATH").is_some_and(|path| {
        path.to_string_lossy()
            .to_lowercase()
            .contains(&marker.to_lowercase())
    });
    named || on_path
}

fn quiet(command: &mut Command) -> &mut Command {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
}

fn record(
    results: &mut impl io::Write,
    attempt: &Attempt,
    exit: Option<i32>,
    output: &str,
) -> io::Result<()> {
    writeln!(
        results,
        "{}",
        json!({"attempt": attempt.key(), "exit": exit, "output": output})
    )
}

fn send(out: &mut impl io::Write, message: &WorkerToHub) -> io::Result<()> {
    serde_json::to_writer(&mut *out, message)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn hello(auth: AuthSource) -> Hello {
    Hello {
        protocol: "1.0".to_owned(),
        effort_applied: "unsupported".to_owned(),
        model_applied: "eawf-jail-probe".to_owned(),
        sdk_version: None,
        cli_version: env!("CARGO_PKG_VERSION").to_owned(),
        auth_source: auth,
        cache_ttl: CacheTtl::FiveMinutes,
    }
}

fn report() -> AgentReport {
    AgentReport {
        verdict: Verdict::Pass,
        criteria: Vec::new(),
        changed_paths: Vec::new(),
        artifacts: Vec::new(),
        followups: Vec::new(),
        summary: "The probe made every attempt of its plan.".to_owned(),
        question_set: None,
    }
}

/// Reads and checks the plan at `path`.
///
/// # Errors
///
/// Returns what is wrong with it: unreadable, not JSON, a field missing
/// or of the wrong type, or a kind no [`Kind`] names.
fn read_plan(path: &Path) -> Result<Plan, String> {
    let bytes =
        fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let plan: Value =
        serde_json::from_slice(&bytes).map_err(|error| format!("the plan is no JSON: {error}"))?;
    let auth = serde_json::from_value(field(&plan, "auth_source")?.clone())
        .map_err(|error| format!("auth_source: {error}"))?;
    let kinds = texts(&plan, "kinds")?
        .into_iter()
        .map(|slug| Kind::parse(slug).ok_or_else(|| format!("kinds: no kind {slug:?}")))
        .collect::<Result<_, String>>()?;
    let rows = texts(&plan, "rows")?
        .into_iter()
        .map(str::to_owned)
        .collect();
    Ok(Plan {
        auth,
        results: field(&plan, "results")?
            .as_str()
            .ok_or("results is no string")?
            .into(),
        kinds,
        rows,
        targets: Targets::from_json(field(&plan, "targets")?)?,
    })
}

fn field<'a>(object: &'a Value, name: &str) -> Result<&'a Value, String> {
    object.get(name).ok_or_else(|| format!("{name} is missing"))
}

/// Returns the field `name` of `object`, a list of strings.
fn texts<'a>(object: &'a Value, name: &str) -> Result<Vec<&'a str>, String> {
    field(object, name)?
        .as_array()
        .ok_or_else(|| format!("{name} is no list"))?
        .iter()
        .map(|item| {
            item.as_str()
                .ok_or_else(|| format!("{name} holds a value that is no string"))
        })
        .collect()
}
