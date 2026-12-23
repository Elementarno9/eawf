//! The probe's work on Unix: read the plan, say hello, start the relay the
//! plan names, run each attempt with `/bin/sh` and record its exit status,
//! then end with a report, or leave a process behind and have the hub kill
//! the jail.
//!
//! The plan is a JSON object:
//!
//! - `auth_source`: the login the hello names, `subscription` or
//!   `api_key`;
//! - `results`: the file the result lines go to, one JSON object
//!   `{"id", "exit"}` per attempt, `exit` null when the attempt ended by a
//!   signal or did not start;
//! - `relay`: null, or `{"program", "socket", "listen"}`: the relay to
//!   start before the first attempt, listening on `listen`;
//! - `rows`: the attempts, each `{"id", "script"}`;
//! - `linger`: null, or `{"id", "seconds"}`: after the attempts, start
//!   `sleep <seconds>`, record its start under `id`, and write a line the
//!   worker protocol does not admit, so the hub stops the Run and kills
//!   the jail with the sleeper inside it.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write as _};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use eawf_model::worker::{
    AgentReport, AuthSource, CacheTtl, Hello, ReportMessage, Verdict, WorkerToHub,
};
use serde_json::{Value, json};

/// How long the relay has to accept its first connection.
const RELAY_WAIT: Duration = Duration::from_secs(5);

/// How often the probe tries the relay's listener while it starts.
const RELAY_POLL: Duration = Duration::from_millis(20);

/// The line that is no message of the worker protocol: the hub ends the
/// Run `protocol_violation` and kills its process at once.
const KILL_LINE: &str = "eawf-jail-probe: end this Run";

/// The probe's plan, read once from the file the test wrote.
struct Plan {
    auth: AuthSource,
    results: PathBuf,
    relay: Option<Relay>,
    rows: Vec<Row>,
    linger: Option<Linger>,
}

/// The relay the attempts reach the proxy through.
struct Relay {
    program: PathBuf,
    socket: PathBuf,
    listen: SocketAddr,
}

/// One attempt: its row id and the shell text that makes it.
struct Row {
    id: String,
    script: String,
}

/// The process left behind for the hub's kill.
struct Linger {
    id: String,
    seconds: u64,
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
    // The relay lives as long as the jail; the probe never waits for it.
    let _relay = plan.relay.as_ref().map(start_relay).transpose()?;
    let mut results = BufWriter::new(File::create(&plan.results)?);
    for row in &plan.rows {
        record(&mut results, &row.id, attempt(&row.script))?;
    }
    let Some(linger) = &plan.linger else {
        results.flush()?;
        return send(
            &mut out,
            &WorkerToHub::Report(Box::new(ReportMessage { report: report() })),
        );
    };
    let sleeper = quiet(Command::new("sleep").arg(linger.seconds.to_string())).spawn();
    record(&mut results, &linger.id, sleeper.is_ok().then_some(0))?;
    results.flush()?;
    drop(results);
    writeln!(out, "{KILL_LINE}")?;
    out.flush()?;
    thread::sleep(Duration::from_secs(linger.seconds));
    Err(io::Error::other("the hub did not end the Run"))
}

/// Runs `script` with `/bin/sh`, its standard streams closed, so nothing
/// reaches the hub but the probe's own protocol lines.
///
/// Returns its exit code; `None` when it ended by a signal or did not
/// start.
fn attempt(script: &str) -> Option<i32> {
    quiet(Command::new("/bin/sh").arg("-c").arg(script))
        .status()
        .ok()
        .and_then(|status| status.code())
}

fn quiet(command: &mut Command) -> &mut Command {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
}

/// Starts the relay and waits until its listener accepts.
///
/// # Errors
///
/// Returns the error of starting it, and `TimedOut` when it does not
/// accept within [`RELAY_WAIT`].
fn start_relay(relay: &Relay) -> io::Result<Child> {
    let child = quiet(
        Command::new(&relay.program)
            .arg(&relay.socket)
            .arg(relay.listen.to_string()),
    )
    .spawn()?;
    let deadline = Instant::now() + RELAY_WAIT;
    while TcpStream::connect(relay.listen).is_err() {
        if Instant::now() > deadline {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("the relay does not listen on {}", relay.listen),
            ));
        }
        thread::sleep(RELAY_POLL);
    }
    Ok(child)
}

fn record(results: &mut impl io::Write, id: &str, exit: Option<i32>) -> io::Result<()> {
    writeln!(results, "{}", json!({"id": id, "exit": exit}))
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
/// Returns what is wrong with it: unreadable, not JSON, or a field
/// missing or of the wrong type.
fn read_plan(path: &Path) -> Result<Plan, String> {
    let bytes =
        fs::read(path).map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let plan: Value =
        serde_json::from_slice(&bytes).map_err(|error| format!("the plan is no JSON: {error}"))?;
    let auth = serde_json::from_value(field(&plan, "auth_source")?.clone())
        .map_err(|error| format!("auth_source: {error}"))?;
    let relay = optional(&plan, "relay")?
        .map(|relay| {
            Ok::<_, String>(Relay {
                program: text(relay, "program")?.into(),
                socket: text(relay, "socket")?.into(),
                listen: text(relay, "listen")?
                    .parse()
                    .map_err(|error| format!("listen: {error}"))?,
            })
        })
        .transpose()?;
    let rows = field(&plan, "rows")?
        .as_array()
        .ok_or("rows is no list")?
        .iter()
        .map(|row| {
            Ok(Row {
                id: text(row, "id")?.to_owned(),
                script: text(row, "script")?.to_owned(),
            })
        })
        .collect::<Result<_, String>>()?;
    let linger = optional(&plan, "linger")?
        .map(|linger| {
            Ok::<_, String>(Linger {
                id: text(linger, "id")?.to_owned(),
                seconds: field(linger, "seconds")?
                    .as_u64()
                    .ok_or("seconds is no whole number")?,
            })
        })
        .transpose()?;
    Ok(Plan {
        auth,
        results: text(&plan, "results")?.into(),
        relay,
        rows,
        linger,
    })
}

fn field<'a>(object: &'a Value, name: &str) -> Result<&'a Value, String> {
    object.get(name).ok_or_else(|| format!("{name} is missing"))
}

/// Returns the field `name` of `object`, `None` when it is null.
fn optional<'a>(object: &'a Value, name: &str) -> Result<Option<&'a Value>, String> {
    field(object, name).map(|value| (!value.is_null()).then_some(value))
}

fn text<'a>(object: &'a Value, name: &str) -> Result<&'a str, String> {
    field(object, name)?
        .as_str()
        .ok_or_else(|| format!("{name} is no string"))
}
