//! The probe of perf check 6: idle memory with no repository and with
//! every registered repository loaded, and CPU over 10 idle minutes.
//!
//! Usage: `perf-c6 --json`, as `cargo xtask perf` runs it, with
//! `EAWF_PERF_BIN_DIR` naming the folder that holds `eawfd`. It prints
//! exactly one JSON row; the exit status is that of
//! [`eawf_testkit::perf::main`].
//!
//! With `EAWF_PERF_TREE` naming a shadow import, a converted tree whose
//! folder is named after its project code, the hub serves that tree too
//! and the row names it.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use eawf_testkit::perf::{self, c6};
    perf::main(c6::CHECK, c6::THRESHOLD, || {
        let shadow = perf::Shadow::from_env()?;
        c6::measure(c6::REPOS, c6::IDLE, shadow.as_ref()).map(|measured| c6::row(&measured))
    })
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("perf-c6: the hub probes measure on Linux only");
    std::process::ExitCode::from(2)
}
