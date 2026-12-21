//! The probe of perf check 7: Tokio workers, blocking threads and inotify
//! instances of a loaded hub.
//!
//! Usage: `perf-c7 --json`, as `cargo xtask perf` runs it, with
//! `EAWF_PERF_BIN_DIR` naming the folder that holds `eawfd`. It prints
//! exactly one JSON row; the exit status is that of
//! [`eawf_testkit::perf::main`].
//!
//! With `EAWF_PERF_TREE` naming a shadow import, a converted tree whose
//! folder is named after its project code, the hub serves that tree too
//! and the row names it.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use eawf_testkit::perf::{self, c7};
    perf::main(c7::CHECK, c7::THRESHOLD, || {
        let shadow = perf::Shadow::from_env()?;
        c7::measure(c7::REPOS, c7::WINDOW, shadow.as_ref()).map(|measured| c7::row(&measured))
    })
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("perf-c7: the hub probes measure on Linux only");
    std::process::ExitCode::from(2)
}
