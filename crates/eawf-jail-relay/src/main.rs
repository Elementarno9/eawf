//! The in-jail relay. Inside the jail's empty network namespace it listens
//! on `127.0.0.1:3128` and forwards each connection to the Run's proxy
//! socket, the one route out of the jail.

use std::process::ExitCode;

/// Refuses until the relay is built: exits 2 with one line on standard
/// error, so a jail started with this build fails closed.
fn main() -> ExitCode {
    eprintln!("eawf-jail-relay: not built");
    ExitCode::from(2)
}
