//! Item `legacy`: whether eawf 0.7.4 is on this machine, and whether its
//! `eawf` is the one `PATH` finds first. Setup never changes it.

use std::path::Path;
use std::process::Stdio;

use eawf_layout::process::command;
use eawf_model::setup::SetupStatus;

use super::{Check, Context, Item, same_path};

/// The folder eawf 0.7.4 keeps in the home folder.
const LEGACY_HOME: &str = ".eawf";

/// The version prefix of an eawf 0.7 binary.
const LEGACY_VERSION: &str = "0.7.";

/// Returns the item.
pub(super) fn item() -> Item {
    Item {
        id: "legacy",
        check,
        fix: None,
    }
}

/// Degraded when the first `eawf` on `PATH` is an eawf 0.7 binary, which
/// shadows this one; ok otherwise, noting a 0.7.4 home folder.
fn check(context: &Context) -> Check {
    let shadow = context
        .first_on_path("eawf")
        .filter(|file| !same_path(file, &context.exe) && is_legacy(file));
    if let Some(file) = shadow {
        return Check {
            status: SetupStatus::Degraded,
            detail: format!(
                "eawf 0.7 at {} is the eawf PATH finds first; it is left untouched",
                file.display()
            ),
            fix: Some(format!(
                "put {} before the folder of {} in PATH",
                context.bin_dir.display(),
                file.display()
            )),
            question: None,
        };
    }
    let detail = if context.user.home.join(LEGACY_HOME).is_dir() {
        "0.7.4 found; it is left untouched; import a repository with eawf import"
    } else {
        "no eawf 0.7 found"
    };
    Check {
        status: SetupStatus::Ok,
        detail: detail.to_owned(),
        fix: None,
        question: None,
    }
}

/// Whether `file --version` prints an eawf 0.7 version: bare, as 0.7.4
/// prints it, or after `eawf `.
fn is_legacy(file: &Path) -> bool {
    command(file)
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|output| {
            let text = String::from_utf8_lossy(&output.stdout);
            let version = text.trim();
            output.status.success()
                && version
                    .strip_prefix("eawf ")
                    .unwrap_or(version)
                    .starts_with(LEGACY_VERSION)
        })
}
