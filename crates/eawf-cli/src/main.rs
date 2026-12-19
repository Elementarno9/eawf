//! `eawf`, the command line interface. It reaches the hub only over its
//! socket.

use clap::Parser;

/// The `eawf` command line.
#[derive(Debug, Parser)]
#[command(name = "eawf", version, about)]
struct Cli {}

fn main() {
    let Cli {} = Cli::parse();
}
