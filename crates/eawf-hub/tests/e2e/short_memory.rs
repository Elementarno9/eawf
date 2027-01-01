//! What the tests that need a worker do on a machine with less available
//! memory than a hub asks for: a hosted macOS runner has about 7 GB in all.
//!
//! No worker starts there, so such a test proves what the hub does instead: it
//! keeps the Run in its queue and tells how much memory is missing.

use std::path::Path;
use std::time::Instant;

use eawf_hub::scheduler::admission::{RESERVE_MB, REVIEWER_SLOT_MB, estimate_mb};
use eawf_jail::activity::Activity;
use eawf_testkit::TestHome;
use serde_json::{Value, json};

use super::plan_to_closed::{POLL, TestResult, WAIT};

/// The memory a hub needs to start the worker of a Task, in MB.
const NEED_MB: u64 = RESERVE_MB + REVIEWER_SLOT_MB + estimate_mb(Activity::Implement);

/// The Run of the first Task that a hub dispatches.
pub(super) const FIRST: &str = "RUN-00000001";

/// Whether this machine has too little memory now for a hub to start a worker,
/// which it prints for whoever reads what the test proved.
///
/// # Errors
///
/// Fails on a Linux machine of the gate, which has the memory: there the
/// shorter test would hide that nothing was closed.
pub(super) fn is_short() -> TestResult<bool> {
    let available_mb = eawf_platform::memory::available_bytes()? / (1024 * 1024);
    if available_mb >= NEED_MB {
        return Ok(false);
    }
    let short = format!("{available_mb} MB are available and a worker needs {NEED_MB} MB");
    if cfg!(target_os = "linux") && std::env::var_os("CI").is_some() {
        return Err(format!("{short}: with CI set, this test must run a worker on Linux").into());
    }
    println!("{short}: the test checks that the hub keeps the Run waiting and starts no worker");
    Ok(true)
}

/// Waits until the hub of `home` says that the first Run of the repository at
/// `main` waits for memory, and checks that it names every amount.
pub(super) fn is_told(home: &TestHome, main: &Path) -> TestResult {
    let deadline = Instant::now() + WAIT;
    let told = loop {
        let told = home.queue(main)?;
        if told["runs"][0]["waiting"] == "memory" {
            break told;
        }
        if Instant::now() > deadline {
            return Err(format!("{FIRST} does not wait for memory: {told}").into());
        }
        std::thread::sleep(POLL);
    };
    let runs: Vec<&Value> = told["runs"].as_array().into_iter().flatten().collect();
    assert_eq!(runs.len(), 1, "{told}");
    assert_eq!(runs[0]["run"], FIRST, "{told}");
    assert_eq!(runs[0]["status"], "QUEUED", "{told}");
    let need = json!([
        told["admission"]["reserve_mb"],
        told["admission"]["reviewer_slot_mb"],
        runs[0]["estimate_mb"],
    ]);
    let known = json!([
        RESERVE_MB,
        REVIEWER_SLOT_MB,
        estimate_mb(Activity::Implement)
    ]);
    assert_eq!(need, known, "{told}");
    let available = told["admission"]["available_mb"].as_u64();
    assert!(available.is_some_and(|mb| mb < NEED_MB), "{told}");
    println!("the hub says: {told}");
    Ok(())
}
