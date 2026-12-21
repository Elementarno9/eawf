//! `eawf validate`: validate the repository's state.

use eawf_layout::Class;
use eawf_model::error::ErrorCode;
use serde_json::json;

use super::Invocation;
use crate::cli::{print_envelope, print_text};
use crate::hub_call;
use crate::usage::Failure;

/// Arguments of `eawf validate`.
#[derive(Debug, clap::Args)]
pub struct Args {}

/// Runs `eawf validate`, which sends nothing: the repository the command
/// runs in must be a managed tree whose repository and local
/// configuration files load under their closed schemas.
///
/// # Errors
///
/// Returns the refusals of the repository lookup (exit 1) and of a
/// configuration file that does not load (exit 2), and the refusal of an
/// eawf 0.6 or 0.7 tree (`store_upgrade_required`, exit 6).
pub fn handle(_args: Args, invocation: &Invocation) -> Result<(), Failure> {
    let repo = hub_call::repository(invocation)?;
    if repo.class != Class::Managed {
        return Err(hub_call::refuse(
            invocation,
            vec![hub_call::refusal(
                ErrorCode::StoreUpgradeRequired,
                format!("{} holds an eawf 0.6 or 0.7 tree", repo.main_root.display()),
                None,
                "run eawf import",
            )],
        ));
    }
    if invocation.json {
        print_envelope(
            &invocation.verb,
            json!({ "main_root": repo.main_root, "valid": true }),
        )
    } else {
        print_text(&format!("valid: {}\n", repo.main_root.display()));
        Ok(())
    }
}
