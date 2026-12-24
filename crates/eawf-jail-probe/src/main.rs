//! The probe worker of the jail escape row tests. Launched through the
//! hub's Run launch, it speaks the worker protocol, makes each escape
//! attempt its plan names from inside the jail and writes one result line
//! per attempt.
//!
//! Usage: `eawf-jail-probe <plan>`, where the plan is a JSON file the row
//! test writes. On Unix each attempt is shell text of the plan; on Windows
//! the probe makes the rows of [`matrix`] from each process kind the plan
//! names.

use std::process::ExitCode;

#[cfg_attr(
    not(windows),
    allow(dead_code, reason = "only the Windows probe runs the discovery check")
)]
mod discovery;
#[allow(
    dead_code,
    reason = "the Windows probe makes the attempts and the Windows row test tallies them"
)]
mod matrix;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
fn main() -> ExitCode {
    unix::main()
}

#[cfg(windows)]
fn main() -> ExitCode {
    windows::main()
}
