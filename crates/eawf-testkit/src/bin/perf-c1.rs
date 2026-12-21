//! The probe of perf check 1: cold bind with 10 registered repositories.
//!
//! Usage: `perf-c1 --json`, as `cargo xtask perf` runs it, with
//! `EAWF_PERF_BIN_DIR` naming the folder that holds `eawfd`. It prints
//! exactly one JSON row; the exit status is that of
//! [`eawf_testkit::perf::main`].
//!
//! With `EAWF_PERF_TREE` naming a shadow import, a converted tree whose
//! folder is named after its project code, the hub serves that tree too
//! and the row names it.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use eawf_testkit::perf::{self, c1};
    perf::main(c1::CHECK, c1::THRESHOLD, || {
        let shadow = perf::Shadow::from_env()?;
        c1::measure(c1::REPOS, shadow.as_ref()).map(|measured| c1::row(&measured))
    })
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("perf-c1: the hub probes measure on Linux only");
    std::process::ExitCode::from(2)
}
