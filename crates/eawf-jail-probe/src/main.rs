//! The probe worker of the jail escape row tests. Launched through the
//! hub's Run launch, it attempts each escape row from inside the jail and
//! writes one result line per attempt.

use std::process::ExitCode;

/// Refuses until the probe is built: exits 2 with one line on standard
/// error, so a row test run against this build fails instead of passing
/// with no attempt made.
fn main() -> ExitCode {
    eprintln!("eawf-jail-probe: not built");
    ExitCode::from(2)
}
