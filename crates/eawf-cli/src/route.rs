//! Routing a command line to the eawf binary of the instance that owns
//! the repository: on Unix the client replaces itself with the owner's
//! `eawf`, on Windows it runs it and exits with its status.

use std::ffi::OsString;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use eawf_config::catalogue::CATALOGUE;
use eawf_config::load::{self, LayerInputs, LayerText};
use eawf_layout::{Class, Env, Hop, INSTANCE_FILE, Installed, Instance, Owner, Repo, Route};
use eawf_model::error::ErrorCode;
use eawf_model::seal::UtcTimestamp;
use serde::Deserialize;
use serde_json::Value;

use crate::cli::Cli;
use crate::hub_call::{self, refusal, refuse};
use crate::usage::{Failure, UsageError};
use crate::verbs::Invocation;

/// The verbs that run in the selected instance whatever owns the
/// repository, each matching itself and every verb below it: those that
/// need no project, those about the instance itself, and the claims,
/// which refuse a repository another instance owns.
const UNROUTED: [&str; 11] = [
    "help",
    "version",
    "verbs",
    "schema",
    "hub",
    "setup",
    "init",
    "repo add",
    "research check",
    "skill check-report",
    "doctor hooks",
];

/// The flag of `eawf repo handover` that claims a repository whose owner
/// is missing; it runs in the selected instance in exactly that state.
const FORCE_ORPHAN: &str = "--force-orphan";

/// The flag that selects the instance; the routed command line carries
/// the owner's in place of the client's.
const INSTANCE_FLAG: &str = "--instance";

/// The record `owner.json` in the runtime folder of the owned repository,
/// closed as the owner's hub writes it.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
#[expect(dead_code, reason = "read only to hold the record to its closed model")]
struct OwnerFile {
    instance: String,
    hub_home: PathBuf,
    version: String,
    store_format: u32,
    claimed_at: UtcTimestamp,
}

/// Hands the command line to the owner's `eawf` when another instance
/// owns the repository it runs in.
///
/// `argv` is the command line, the program first; `cli` its parse; `verb`
/// its command path, such as `task show`.
///
/// Returns `None` when this process serves the command, else the status
/// to exit with: the owner's binary's on Windows, 4 when the owner is not
/// installed, its binary cannot be run or `owner.json` is unreadable, and
/// 1 for an instance name that is not one. On Unix a hand-over that
/// succeeds never returns.
pub fn route(argv: &[OsString], cli: &Cli, verb: &str) -> Option<ExitCode> {
    if UNROUTED
        .iter()
        .any(|unrouted| verb == *unrouted || verb.starts_with(&format!("{unrouted} ")))
    {
        return None;
    }
    let env = Env::from_process();
    let invocation = Invocation {
        verb: verb.to_owned(),
        json: cli.json,
        instance: cli.instance.clone(),
        workspace: cli.workspace.clone(),
        no_input: cli.no_input,
    };
    let name = hub_call::instance_name(cli.instance.as_deref());
    let client = match Instance::parse(&name) {
        Ok(client) => client,
        Err(error) => {
            let usage = UsageError {
                message: format!("instance {name:?}: {error}"),
                entity_ref: Some(name),
                remediation: "name an instance of lowercase letters, digits and hyphens".to_owned(),
            };
            return Some(Failure::from(usage).print(verb, cli.json));
        }
    };
    // Outside a managed repository the verb itself reports.
    let repo = hub_call::discover(&invocation)
        .ok()
        .filter(|repo| repo.class == Class::Managed)?;
    let owner_missing = |message: String, remediation: String| {
        let entity_ref = Some(repo.main_root.display().to_string());
        let errors = vec![refusal(
            ErrorCode::OwnerInstanceMissing,
            message,
            entity_ref,
            &remediation,
        )];
        Some(refuse(&invocation, errors).print(verb, cli.json))
    };
    let orphan_claim = verb == "repo handover"
        && argv
            .iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == FORCE_ORPHAN);
    let code = || project_code(&repo);
    match eawf_layout::route(&client, &env, owner(&repo), "eawf", installed) {
        Route::Here => None,
        Route::Missing(_) | Route::Unreadable(_) if orphan_claim => None,
        Route::Owner(hop) => {
            if !cli.quiet {
                let _ = writeln!(
                    std::io::stderr(),
                    "eawf: {} is owned by instance {}; using its eawf {}",
                    code(),
                    hop.owner.as_str(),
                    hop.version
                );
            }
            match hand_over(&hop, &client, argv) {
                Ok(status) => Some(status),
                Err(error) => owner_missing(
                    format!("cannot run {}: {error}", hop.binary.display()),
                    format!(
                        "reinstall instance {} or run eawf repo handover {} --to {} {FORCE_ORPHAN}",
                        hop.owner.as_str(),
                        code(),
                        client.as_str()
                    ),
                ),
            }
        }
        Route::Missing(owner) => owner_missing(
            format!(
                "{} is owned by instance {owner}, which is not installed",
                code()
            ),
            format!(
                "reinstall it or run eawf repo handover {} --to {} {FORCE_ORPHAN}",
                code(),
                client.as_str()
            ),
        ),
        Route::Unreadable(reason) => owner_missing(
            format!("{}: owner.json unreadable ({reason})", code()),
            format!(
                "run eawf repo handover {} --to {} {FORCE_ORPHAN}",
                code(),
                client.as_str()
            ),
        ),
    }
}

/// Reads and parses the `owner.json` of `repo`; a file that cannot be read
/// counts as unreadable.
fn owner(repo: &Repo) -> Owner {
    let bytes = match eawf_layout::read_owner(repo) {
        Ok(None) => return Owner::Unclaimed,
        Ok(Some(bytes)) => bytes,
        Err(error) => return Owner::Unreadable(error.to_string()),
    };
    match serde_json::from_slice::<OwnerFile>(&bytes) {
        Ok(record) => Owner::Claimed {
            instance: record.instance,
            hub_home: record.hub_home,
        },
        Err(error) => Owner::Unreadable(error.to_string()),
    }
}

/// Reads `bin_dir` and `version` from the install record in `hub_home`.
fn installed(hub_home: &Path) -> Option<Installed> {
    let record: Value =
        serde_json::from_slice(&fs::read(hub_home.join(INSTANCE_FILE)).ok()?).ok()?;
    Some(Installed {
        bin_dir: PathBuf::from(record.get("bin_dir")?.as_str()?),
        version: record.get("version")?.as_str()?.to_owned(),
    })
}

/// The project code `.ea/config.toml` of `repo` declares; the main
/// checkout's path when the file does not load, as the owner then
/// reports it.
fn project_code(repo: &Repo) -> String {
    fs::read_to_string(repo.config())
        .ok()
        .and_then(|text| {
            let inputs = LayerInputs {
                repository: Some(LayerText {
                    file: Repo::CONFIG_REL,
                    text: &text,
                }),
                ..LayerInputs::default()
            };
            load::layers(&CATALOGUE, &inputs).ok()?.repository
        })
        .map_or_else(
            || repo.main_root.display().to_string(),
            |file| file.model.project.code.to_string(),
        )
}

/// The client's arguments without the program name and without any
/// `--instance` of its own before `--`.
fn passed_on(argv: &[OsString]) -> Vec<OsString> {
    let mut passed = Vec::with_capacity(argv.len());
    let mut args = argv.iter().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--" {
            passed.push(arg.clone());
            passed.extend(args.cloned());
            break;
        }
        if arg == INSTANCE_FLAG {
            args.next();
        } else if !arg
            .to_str()
            .is_some_and(|arg| arg.starts_with(&format!("{INSTANCE_FLAG}=")))
        {
            passed.push(arg.clone());
        }
    }
    passed
}

/// Replaces this process with the owner's binary.
///
/// # Errors
///
/// Returns the error of the `exec`; on success it does not return.
#[cfg(unix)]
fn hand_over(hop: &Hop, client: &Instance, argv: &[OsString]) -> std::io::Result<ExitCode> {
    use std::os::unix::process::CommandExt as _;
    Err(hop.command(client, passed_on(argv)).exec())
}

/// Runs the owner's binary with the three streams inherited, waits, and
/// returns its status; a status the process cannot exit with is 1.
///
/// # Errors
///
/// Returns the error of starting or waiting for the binary.
#[cfg(not(unix))]
fn hand_over(hop: &Hop, client: &Instance, argv: &[OsString]) -> std::io::Result<ExitCode> {
    let status = hop.command(client, passed_on(argv)).status()?;
    Ok(status
        .code()
        .and_then(|code| u8::try_from(code).ok())
        .map_or(ExitCode::FAILURE, ExitCode::from))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::passed_on;

    fn argv(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn passed_on_drops_the_program_and_the_clients_instance_flag() {
        assert_eq!(
            passed_on(&argv(&["eawf", "--instance", "dev", "status", "--json"])),
            argv(&["status", "--json"])
        );
        assert_eq!(
            passed_on(&argv(&["eawf", "status", "--instance=dev", "-w", "x"])),
            argv(&["status", "-w", "x"])
        );
        assert_eq!(
            passed_on(&argv(&["eawf", "hook", "run", "--", "--instance", "dev"])),
            argv(&["hook", "run", "--", "--instance", "dev"])
        );
        assert_eq!(passed_on(&argv(&["eawf"])), argv(&[]));
        assert_eq!(passed_on(&[]), argv(&[]));
    }
}
