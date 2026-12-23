//! Item `binary`: this binary's version and the instance it compiles in,
//! and whether its folder is on `PATH`.

use eawf_layout::BUILD_INSTANCE;
use eawf_model::setup::SetupStatus;

use super::{Check, Context, Item, same_path};

/// The instance a contributor build compiles in.
const DEV_INSTANCE: &str = "dev";

/// Returns the item.
pub(super) fn item() -> Item {
    Item {
        id: "binary",
        check,
        fix: None,
    }
}

/// Degraded for a contributor build, and for a binary whose folder is not
/// on `PATH`, with the fix that adds it.
fn check(context: &Context) -> Check {
    let dir = &context.bin_dir;
    let on_path = context
        .path_dirs()
        .iter()
        .any(|entry| same_path(entry, dir));
    let place = if on_path { "on PATH" } else { "not on PATH" };
    let mut detail = format!(
        "eawf {} (instance {BUILD_INSTANCE}) in {}, {place}",
        context.version,
        dir.display()
    );
    let contributor = BUILD_INSTANCE == DEV_INSTANCE;
    if contributor {
        detail.push_str("; a contributor build");
    }
    Check {
        status: if contributor || !on_path {
            SetupStatus::Degraded
        } else {
            SetupStatus::Ok
        },
        detail,
        fix: (!on_path).then(|| format!("add {} to PATH", dir.display())),
        question: None,
    }
}
