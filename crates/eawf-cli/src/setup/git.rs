//! Item `git`: whether `git --version` succeeds.

use std::process::Stdio;

use eawf_layout::System;
use eawf_layout::process::command;
use eawf_model::setup::SetupStatus;

use super::{Check, Context, Item};

/// Returns the item.
pub(super) fn item() -> Item {
    Item {
        id: "git",
        check,
        fix: None,
    }
}

/// Ok with the version git prints; missing, with the install hint of the
/// platform, when git does not run or fails.
fn check(context: &Context) -> Check {
    let output = command("git")
        .arg("--version")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let failed = match output {
        Ok(output) if output.status.success() => {
            return Check {
                status: SetupStatus::Ok,
                detail: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
                fix: None,
                question: None,
            };
        }
        Ok(output) => format!("git --version failed with {}", output.status),
        Err(error) => format!("git does not run: {error}"),
    };
    Check {
        status: SetupStatus::Missing,
        detail: failed,
        fix: Some(install_hint(context.user.system).to_owned()),
        question: None,
    }
}

/// The command that installs git on `system`.
const fn install_hint(system: System) -> &'static str {
    match system {
        System::Linux => {
            "install git with the system package manager, such as sudo apt install git"
        }
        System::MacOs => "xcode-select --install",
        System::Windows => "winget install --id Git.Git --exact",
    }
}
