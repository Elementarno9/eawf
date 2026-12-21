//! `eawfd`, the hub daemon.

fn main() -> std::process::ExitCode {
    eawf_hub::boot::main(std::env::args_os())
}
