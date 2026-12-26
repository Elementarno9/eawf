//! Routing a hook to the binary of the instance that owns the repository.
//!
//! The hook reads its payload from standard input before it knows the
//! repository, so the owner's hook cannot inherit it: on every system the
//! hook starts the owner's hook, writes the payload to it, waits and exits
//! 0, as every hook does whatever its child exits with; a failing child
//! leaves a health row.

use std::ffi::OsString;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, ExitStatus, Stdio};

use eawf_layout::{Env, Hop, INSTANCE_FILE, Installed, Owner, Repo, Route};
use serde_json::Value;

use crate::health::{Code, Failure, Health};
use crate::probe::Target;

/// The flag a routing client puts first to select the owner's instance.
const INSTANCE_FLAG: &str = "--instance";

/// The fields of `owner.json`, all required, as the hub writes them.
const OWNER_FIELDS: [&str; 5] = [
    "instance",
    "hub_home",
    "version",
    "store_format",
    "claimed_at",
];

/// Splits a leading `--instance <name>` off `args`, the hook's arguments
/// without the program name. Returns the name, if given, and the
/// remaining arguments.
pub fn split_instance(mut args: Vec<OsString>) -> (Option<String>, Vec<OsString>) {
    if args.len() >= 2 && args[0] == INSTANCE_FLAG {
        let name = args[1].to_string_lossy().into_owned();
        args.drain(..2);
        return (Some(name), args);
    }
    (None, args)
}

/// Hands the call to the owner's hook when another instance owns `repo`.
///
/// `target` is this hook's instance; `args` the arguments to pass on,
/// without the program name and any `--instance`; `payload` the bytes read
/// from standard input; `health` the log a refusal appends to.
///
/// Returns `None` when this hook serves the call, else the status to exit
/// with: success once the owner's hook ran, after one `owner_hook_failed`
/// row per session when it failed, or success after one
/// `owner_instance_missing` row per session when the owner is not
/// installed, its hook cannot be started or `owner.json` is unreadable.
pub fn route(
    repo: &Repo,
    target: &Target,
    args: &[OsString],
    payload: &[u8],
    health: &Health<'_>,
) -> Option<ExitCode> {
    let route = eawf_layout::route(
        &target.instance,
        &Env::from_process(),
        owner(repo),
        "eawf-hook",
        installed,
    );
    let detail = match route {
        Route::Here => return None,
        Route::Owner(hop) => match hand_over(&hop, target, args, payload) {
            Ok(status) => {
                if !status.success() {
                    health.report_once(&Failure {
                        hook: "route",
                        code: Code::OwnerHookFailed,
                        error: Code::OwnerHookFailed.as_str().to_owned(),
                        detail: format!("the owner's hook ended with {status}"),
                    });
                }
                return Some(ExitCode::SUCCESS);
            }
            Err(error) => format!("cannot start {}: {error}", hop.binary.display()),
        },
        Route::Missing(owner) => format!("owned by instance {owner}, which is not installed"),
        Route::Unreadable(reason) => format!("owner.json unreadable ({reason})"),
    };
    health.report_once(&Failure {
        hook: "route",
        code: Code::OwnerInstanceMissing,
        error: Code::OwnerInstanceMissing.as_str().to_owned(),
        detail,
    });
    Some(ExitCode::SUCCESS)
}

/// Runs the owner's hook with `payload` on its standard input and the
/// other streams inherited, and waits for it. Returns its exit status,
/// which the caller keeps from the host: a hook never blocks its host by
/// its exit, and a panic would reach the host as a failure.
///
/// # Errors
///
/// Returns the operating system error of a hook that cannot be started
/// or waited for.
fn hand_over(
    hop: &Hop,
    target: &Target,
    args: &[OsString],
    payload: &[u8],
) -> std::io::Result<ExitStatus> {
    let mut child = hop
        .command(&target.instance, args)
        .stdin(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        // An owner's hook that exits without reading its input still gets
        // its status reported.
        let _ = stdin.write_all(payload);
    }
    child.wait()
}

/// Reads and parses the `owner.json` of `repo`; a file that cannot be read
/// counts as unreadable.
fn owner(repo: &Repo) -> Owner {
    match eawf_layout::read_owner(repo) {
        Ok(None) => Owner::Unclaimed,
        Ok(Some(bytes)) => parse_owner(&bytes),
        Err(error) => Owner::Unreadable(error.to_string()),
    }
}

/// Parses `owner.json` as closed as the hub's model: an object of exactly
/// [`OWNER_FIELDS`], strings but for the numeric `store_format`.
fn parse_owner(bytes: &[u8]) -> Owner {
    let value: Value = match serde_json::from_slice(bytes) {
        Ok(value) => value,
        Err(error) => return Owner::Unreadable(error.to_string()),
    };
    let Some(fields) = value.as_object() else {
        return Owner::Unreadable("not a JSON object".to_owned());
    };
    if let Some(unknown) = fields
        .keys()
        .find(|key| !OWNER_FIELDS.contains(&key.as_str()))
    {
        return Owner::Unreadable(format!("unknown field {unknown:?}"));
    }
    let text = |name: &str| fields.get(name).and_then(Value::as_str);
    let format = fields
        .get("store_format")
        .and_then(Value::as_u64)
        .and_then(|format| u32::try_from(format).ok());
    match (
        text("instance"),
        text("hub_home"),
        text("version"),
        format,
        text("claimed_at"),
    ) {
        (Some(instance), Some(hub_home), Some(_), Some(_), Some(_)) => Owner::Claimed {
            instance: instance.to_owned(),
            hub_home: PathBuf::from(hub_home),
        },
        _ => Owner::Unreadable("a field is missing or has another type".to_owned()),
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

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use eawf_layout::Owner;

    use super::{parse_owner, split_instance};

    fn args(words: &[&str]) -> Vec<OsString> {
        words.iter().map(OsString::from).collect()
    }

    #[test]
    fn split_instance_takes_only_a_leading_flag_with_its_value() {
        assert_eq!(
            split_instance(args(&["--instance", "dev", "Stop"])),
            (Some("dev".to_owned()), args(&["Stop"]))
        );
        assert_eq!(
            split_instance(args(&["Stop", "--instance", "dev"])),
            (None, args(&["Stop", "--instance", "dev"]))
        );
        assert_eq!(
            split_instance(args(&["--instance"])),
            (None, args(&["--instance"]))
        );
        assert_eq!(split_instance(Vec::new()), (None, Vec::new()));
    }

    #[test]
    fn parse_owner_reads_the_closed_record() {
        let record = br#"{"instance":"dev","hub_home":"/h","version":"0.1.0","store_format":2,"claimed_at":"2026-01-01T00:00:00Z"}"#;
        assert_eq!(
            parse_owner(record),
            Owner::Claimed {
                instance: "dev".to_owned(),
                hub_home: PathBuf::from("/h"),
            }
        );
    }

    #[test]
    fn parse_owner_refuses_broken_json_extra_or_missing_fields_and_wrong_types() {
        for broken in [
            &b"{"[..],
            b"[]",
            br#"{"instance":"dev","hub_home":"/h","version":"0.1.0","store_format":2}"#,
            br#"{"instance":"dev","hub_home":"/h","version":"0.1.0","store_format":"2","claimed_at":"x"}"#,
            br#"{"instance":"dev","hub_home":"/h","version":"0.1.0","store_format":2,"claimed_at":"x","extra":1}"#,
        ] {
            assert!(
                matches!(parse_owner(broken), Owner::Unreadable(_)),
                "{}",
                String::from_utf8_lossy(broken)
            );
        }
    }
}
