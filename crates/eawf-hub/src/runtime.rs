//! The hub's Tokio runtime. The hub mostly waits on input and output: two
//! worker threads gave the best ping tail under a write flood, and file
//! reads, syncs and git calls run on a blocking pool far smaller than
//! Tokio's default of 512 threads.

use std::io;
use std::time::Duration;

use tokio::runtime::{Builder, Runtime};

/// The worker threads that run every task.
pub const WORKER_THREADS: usize = 2;

/// The most threads the blocking pool starts at once.
pub const MAX_BLOCKING_THREADS: usize = 16;

/// How long an idle blocking thread lives before it exits.
pub const BLOCKING_KEEP_ALIVE: Duration = Duration::from_secs(10);

/// Builds the hub runtime with its I/O and timer drivers.
///
/// # Errors
///
/// Returns the operating system error when a driver or a worker thread
/// cannot be created.
pub fn build() -> io::Result<Runtime> {
    Builder::new_multi_thread()
        .worker_threads(WORKER_THREADS)
        .max_blocking_threads(MAX_BLOCKING_THREADS)
        .thread_keep_alive(BLOCKING_KEEP_ALIVE)
        .thread_name("eawfd")
        .enable_all()
        .build()
}
