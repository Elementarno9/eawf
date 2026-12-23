//! Item `hub`: the hub service of this user, installed by
//! `eawf hub install` and checked by one ping.
//!
//! The check reads the supervisor's unit, or the autostart value on
//! Windows, before it connects: a client connection is what makes the
//! supervisor start the hub, so a machine without the unit is never
//! touched. The fix runs `eawf hub install` of this binary, so the units
//! are the ones that verb writes.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use eawf_layout::Endpoint;
use eawf_layout::process::command;
use eawf_model::protocol::HubExecutable;
use eawf_model::setup::{SetupOption, SetupQuestion, SetupStatus};
use eawf_platform::supervisor::{HubService, Supervision};
use serde_json::Value;

use super::{Check, Context, Fix, Item, Outcome, same_path};
use crate::client::Client;

/// The option that installs the hub service, and the one that leaves it.
const INSTALL: &str = "install";
const SKIP: &str = "skip";

/// The fix of a hub service that runs another build than this binary's.
const REINSTALL: &str = "eawf hub install";

/// Returns the item.
pub(super) const fn item() -> Option<Item> {
    Some(Item {
        id: "hub",
        check,
        fix: Some(Fix {
            options: &[INSTALL, SKIP],
            apply,
        }),
    })
}

/// Missing, asking to install, when no unit is installed or the hub does
/// not answer; degraded with the fix `eawf hub install` when the unit or
/// the answering hub runs another `eawfd` than this binary's, or an
/// older build of it; ok when the hub this binary's unit names answers.
fn check(context: &Context) -> Check {
    let service = match service(context) {
        Ok(service) => service,
        Err(error) => {
            return Check {
                status: SetupStatus::Degraded,
                detail: format!("cannot render the supervisor units: {error}"),
                fix: Some("install eawf under a path without control characters".to_owned()),
                question: None,
            };
        }
    };
    let expected = expected_eawfd(&service);
    match installed(context, &service) {
        Ok(Supervision::Current) => {}
        Ok(Supervision::Missing) => return missing("no hub service for this user".to_owned()),
        Ok(Supervision::Stale { binary }) => {
            let runs = binary.map_or_else(
                || "a binary it does not name".to_owned(),
                |binary| binary.display().to_string(),
            );
            return reinstall(format!(
                "the hub service runs {runs}, not {}",
                expected.display()
            ));
        }
        Err(error) => return reinstall(format!("cannot read the hub service: {error}")),
    }
    let client = match Client::connect(&context.roots.endpoint) {
        Ok(client) => client,
        Err(error) => {
            return missing(format!(
                "the hub service is installed, but the hub does not answer: {error}"
            ));
        }
    };
    match client.hub_executable() {
        None => reinstall("the hub names no executable".to_owned()),
        Some(started) if !same_path(&started.path, &expected) => reinstall(format!(
            "the hub runs {}, not {}",
            started.path.display(),
            expected.display()
        )),
        Some(started) if !on_disk(started) => reinstall(format!(
            "the hub runs an older build of {}",
            started.path.display()
        )),
        Some(started) => Check {
            status: SetupStatus::Ok,
            detail: format!("the hub answers ping and runs {}", started.path.display()),
            fix: None,
            question: None,
        },
    }
}

fn missing(detail: String) -> Check {
    let option = |id: &str, label: &str, recommended| SetupOption {
        id: id.to_owned(),
        label: label.to_owned(),
        recommended,
    };
    Check {
        status: SetupStatus::Missing,
        detail,
        fix: Some(format!("eawf setup --answer hub={INSTALL}")),
        question: Some(SetupQuestion {
            id: "hub".to_owned(),
            text: "Install and start the hub service for this user?".to_owned(),
            options: vec![
                option(INSTALL, "run eawf hub install, then ping the hub", true),
                option(SKIP, "install nothing", false),
            ],
        }),
    }
}

fn reinstall(detail: String) -> Check {
    Check {
        status: SetupStatus::Degraded,
        detail,
        fix: Some(REINSTALL.to_owned()),
        question: None,
    }
}

/// The hub service of the selected instance as this binary's
/// `hub install` writes it.
fn service(context: &Context) -> Result<HubService, eawf_platform::supervisor::UnitError> {
    let socket = match &context.roots.endpoint {
        Endpoint::Socket(path) => path.as_path(),
        // The autostart value names no socket; the units take any
        // absolute path.
        Endpoint::Pipe(_) => context.roots.hub_home.as_path(),
    };
    HubService::new(&context.instance, &context.bin_dir, socket)
}

/// The `eawfd` this binary's unit runs.
fn expected_eawfd(service: &HubService) -> PathBuf {
    if cfg!(windows) {
        service.eawfd_exe()
    } else {
        service.eawfd()
    }
}

/// Whether the file at the hub's executable path is still the one the hub
/// started from: the same length and modification time.
fn on_disk(started: &HubExecutable) -> bool {
    std::fs::metadata(&started.path)
        .ok()
        .and_then(|metadata| HubExecutable::from_metadata(started.path.clone(), &metadata))
        .as_ref()
        == Some(started)
}

/// Reads the installed systemd service or launchd agent of `service` and
/// compares the binary it runs with this binary's `eawfd`.
#[cfg(unix)]
fn installed(context: &Context, service: &HubService) -> std::io::Result<Supervision> {
    use eawf_platform::supervisor::UnitFile;

    let (folder, unit) = if cfg!(target_os = "macos") {
        (
            context.user.home.join("Library").join("LaunchAgents"),
            service.launchd_agent(),
        )
    } else {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .unwrap_or_else(|| context.user.home.join(".config"));
        let [_, unit] = service.systemd_units();
        (config.join("systemd").join("user"), unit)
    };
    let found = UnitFile::read(&folder, &unit.name)?;
    Ok(service.check_unit(found.as_ref()))
}

/// Reads the autostart value of `service` and compares the binary it
/// runs with this binary's `eawfd.exe`.
#[cfg(windows)]
fn installed(_context: &Context, service: &HubService) -> std::io::Result<Supervision> {
    use eawf_platform::supervisor::{RUN_KEY, read_run_value};

    let found = read_run_value(RUN_KEY, &service.run_value().name)?;
    Ok(service.check_run_value(found.as_ref()))
}

/// Runs `eawf hub install` of this binary for the selected instance and
/// returns the unit files it wrote; the re-check that follows is the
/// ping.
fn apply(context: &Context, option: &str) -> Result<Outcome, String> {
    if option == SKIP {
        return Ok(Outcome::Declined);
    }
    let output = command(&context.exe)
        .args(["--json", "--instance", &context.instance, "hub", "install"])
        .stdin(Stdio::null())
        .output()
        .map_err(|error| format!("cannot run {}: {error}", context.exe.display()))?;
    let document: Value = serde_json::from_slice(&output.stdout).map_err(|_| {
        format!(
            "eawf hub install exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )
    })?;
    if !output.status.success() {
        let error = &document["errors"][0];
        return Err(format!(
            "eawf hub install failed: {}; {}",
            error["message"].as_str().unwrap_or_default(),
            error["remediation"].as_str().unwrap_or_default()
        ));
    }
    // The autostart value on Windows is no file, so only paths are kept.
    let written = document["result"]["units"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .map(Path::to_path_buf)
        .collect();
    Ok(Outcome::Fixed(written))
}
