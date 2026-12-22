//! `eawf-hook`, the hook and status line binary the runtime plugins call.
//! It sends one request to the hub over a blocking socket and returns.
//!
//! Every hook call exits 0. Outside a managed repository it writes nothing,
//! creates no file and opens no connection; inside one, an infrastructure
//! error becomes one health row and one catalogue line, and the call
//! passes. The first arguments `statusline` and `health-ack` select the
//! status line and its acknowledgement instead of a hook.

mod catalogue;
mod guard;
mod health;
mod hub;
mod payload;
mod probe;
mod route;
mod statusline;

use std::ffi::{OsStr, OsString};
use std::io::Read as _;
use std::process::ExitCode;

use eawf_layout::{Class, Env, Repo};

use crate::catalogue::Message;
use crate::health::{Code, Failure, Health};
use crate::payload::{Event, Payload};

/// The variable that turns every hook off before the probe.
const HOOKS_VAR: &str = "EAWF_HOOKS";

/// The first argument of a hook entry an eawf 0.7 plugin installed, which
/// `eawf hook run` forwards with the event after it.
const LEGACY_VERB: &str = "legacy-run";

fn main() -> ExitCode {
    let first = std::env::args_os().nth(1);
    let verb = first.as_deref().and_then(OsStr::to_str);
    if verb == Some(statusline::VERB) {
        return statusline::main();
    }
    if verb == Some(statusline::ACK_VERB) {
        return statusline::ack_main();
    }
    if std::env::var_os(HOOKS_VAR).is_some_and(|value| value == "off") {
        return ExitCode::SUCCESS;
    }
    if verb == Some(LEGACY_VERB) {
        legacy_run(&std::env::args_os().nth(2).unwrap_or_default());
        return ExitCode::SUCCESS;
    }
    let (flag, args) = route::split_instance(std::env::args_os().skip(1).collect());
    let call = Call {
        flag,
        event_arg: args.first().cloned().unwrap_or_default(),
        args,
    };
    let event = call.event_arg.to_str().and_then(Event::parse);
    // The raw bytes are kept for an owner's hook that takes the call.
    let mut input = Vec::new();
    let payload = std::io::stdin()
        .lock()
        .read_to_end(&mut input)
        .map_err(|error| format!("cannot read the payload: {error}"))
        .and_then(|_| Payload::read(input.as_slice()));
    match discover(payload.as_ref().ok()) {
        Some(repo) => serve(&repo, &call, event, payload, &input),
        None => ExitCode::SUCCESS,
    }
}

/// The command line of one hook call.
struct Call {
    /// The value of a leading `--instance`.
    flag: Option<String>,
    /// The event argument as given.
    event_arg: OsString,
    /// The arguments after any `--instance`, the event first.
    args: Vec<OsString>,
}

/// Finds the repository of the payload's `cwd`, else of the process
/// directory. `None` outside a repository eawf knows and wherever the
/// lookup fails, git missing included: the hook stands down there.
fn discover(payload: Option<&Payload>) -> Option<Repo> {
    let process_dir = std::env::current_dir().ok()?;
    let cwd = payload
        .and_then(|payload| payload.cwd.as_ref())
        .map(|cwd| process_dir.join(cwd))
        .filter(|cwd| cwd.is_dir())
        .unwrap_or(process_dir);
    Repo::discover(&cwd, &Env::from_process()).ok()
}

/// Answers one event in a repository of a known class and returns the
/// status to exit with.
fn serve(
    repo: &Repo,
    call: &Call,
    event: Option<Event>,
    payload: Result<Payload, String>,
    input: &[u8],
) -> ExitCode {
    match repo.class {
        Class::Legacy07 => {
            if event == Some(Event::SessionStart) {
                catalogue::emit_context(Event::SessionStart.name(), &Message::LegacyLayout);
            }
            ExitCode::SUCCESS
        }
        Class::Legacy06 => ExitCode::SUCCESS,
        Class::Managed => {
            let session_id = payload
                .as_ref()
                .ok()
                .and_then(|payload| payload.session_id.clone());
            let health = Health::new(
                repo,
                call.event_arg.to_string_lossy().into_owned(),
                event.map_or("unknown", Event::name),
                session_id,
            );
            managed(repo, &health, call, event, payload, input)
        }
    }
}

/// The managed path: the event and payload checks, the routing, format
/// and registration steps of the probe, the guard on PreToolUse, then the
/// hub ping. A step before the guard that cannot proceed ends the path,
/// an infrastructure error with its health row; the hook of another
/// instance that owns the repository takes the call. Returns success in
/// every case, a failing owner's hook included.
fn managed(
    repo: &Repo,
    health: &Health<'_>,
    call: &Call,
    event: Option<Event>,
    payload: Result<Payload, String>,
    input: &[u8],
) -> ExitCode {
    let Some(event) = event else {
        health.report(&probe_failure(
            "event",
            Code::EventUnknown,
            "the command line names no event this hook serves".to_owned(),
        ));
        return ExitCode::SUCCESS;
    };
    let payload = match payload {
        Ok(payload) => payload,
        Err(detail) => {
            health.report(&probe_failure("payload", Code::PayloadInvalid, detail));
            return ExitCode::SUCCESS;
        }
    };
    let target = match probe::target(call.flag.as_deref()) {
        Ok(target) => target,
        Err(detail) => {
            health.report(&probe_failure("probe", Code::InstanceUnresolved, detail));
            return ExitCode::SUCCESS;
        }
    };
    if let Some(status) = route::route(repo, &target, &call.args, input, health) {
        return status;
    }
    let tree = match probe::tree(repo) {
        Ok(tree) => tree,
        Err(detail) => {
            health.report(&probe_failure("probe", Code::ConfigUnreadable, detail));
            return ExitCode::SUCCESS;
        }
    };
    let session_start = event == Event::SessionStart;
    if tree.format > probe::FORMAT_MAX {
        if session_start {
            catalogue::emit_context(
                event.name(),
                &Message::StoreFormatNewer {
                    code: &tree.code,
                    found: tree.format,
                    version: env!("CARGO_PKG_VERSION"),
                    max: probe::FORMAT_MAX,
                },
            );
        }
        return ExitCode::SUCCESS;
    }
    match probe::registered(&target.roots.hub_home, &tree.code, &repo.main_root) {
        Ok(true) => {}
        Ok(false) => {
            if session_start {
                catalogue::emit_context(event.name(), &Message::NotRegistered { code: &tree.code });
            }
            return ExitCode::SUCCESS;
        }
        Err(detail) => {
            health.report(&probe_failure("probe", Code::RegistryUnreadable, detail));
            return ExitCode::SUCCESS;
        }
    }
    if event == Event::PreToolUse {
        guard::check(repo, &target.roots, health, &payload);
    }
    if let Err(failure) = hub::ping(&target) {
        if failure.code == Code::HubUnsupervised {
            health.report_once(&failure);
        } else {
            health.report(&failure);
        }
    }
    ExitCode::SUCCESS
}

/// Stands down a hook entry of an eawf 0.7 plugin for `event_arg`, its
/// 0.7 event name: in a managed repository it appends one
/// `stale_plugin_bundle` row per session and answers `session_start` with
/// the plugin update line; elsewhere it does nothing.
fn legacy_run(event_arg: &OsStr) {
    let payload = Payload::read(std::io::stdin().lock());
    let Some(repo) = discover(payload.as_ref().ok()).filter(|repo| repo.class == Class::Managed)
    else {
        return;
    };
    let session_start = event_arg == "session_start";
    let session_id = payload.ok().and_then(|payload| payload.session_id);
    let event_name = if session_start {
        Event::SessionStart.name()
    } else {
        "unknown"
    };
    let health = Health::new(
        &repo,
        event_arg.to_string_lossy().into_owned(),
        event_name,
        session_id,
    );
    health.record_once(&Failure {
        hook: "legacy",
        code: Code::StalePluginBundle,
        error: Code::StalePluginBundle.as_str().to_owned(),
        detail: "an eawf 0.7 plugin entry called eawf hook run".to_owned(),
    });
    if session_start {
        catalogue::emit_context(Event::SessionStart.name(), &Message::PluginStale);
    }
}

/// A failure of a step before the hub call.
fn probe_failure(hook: &'static str, code: Code, detail: String) -> Failure {
    Failure {
        hook,
        code,
        error: code.as_str().to_owned(),
        detail,
    }
}
