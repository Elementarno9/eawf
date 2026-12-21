//! `eawf`, the command line interface. It reaches the hub only over its
//! socket.

mod catalogue;
mod cli;
mod hub_call;
mod payload;
mod route;
mod usage;
mod verbs;

use std::process::ExitCode;

fn main() -> ExitCode {
    cli::run(std::env::args_os().collect())
}
