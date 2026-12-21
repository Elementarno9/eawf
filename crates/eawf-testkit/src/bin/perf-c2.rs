//! The probe of perf check 2: ready with the page cache of the measured
//! tree evicted.
//!
//! Usage: `perf-c2 --json`, as `cargo xtask perf` runs it, with
//! `EAWF_PERF_BIN_DIR` naming the folder that holds `eawfd`. It prints
//! exactly one JSON row; the exit status is that of
//! [`eawf_testkit::perf::main`].
//!
//! The measured tree is the shadow import `EAWF_PERF_TREE` names, a
//! converted tree whose folder is named after its project code; without
//! it, a repository the probe generates.

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    use eawf_testkit::perf::{self, c2};
    perf::main(c2::CHECK, c2::THRESHOLD, || {
        let tree = std::env::var_os(c2::TREE_VAR).map_or(
            c2::Tree::Generated {
                records: c2::RECORDS,
            },
            |folder| c2::Tree::Shadow(folder.into()),
        );
        c2::measure(&tree).map(|measured| c2::row(&measured))
    })
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("perf-c2: the hub probes measure on Linux only");
    std::process::ExitCode::from(2)
}
