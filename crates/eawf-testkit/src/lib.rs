//! A test hub in a temporary home, owned by a throwaway `test-<8 hex>`
//! instance, and the perf probes that measure the hub.

pub mod binary;
mod hub;
#[cfg(target_os = "linux")]
pub mod perf;
pub mod shipped;
#[cfg(unix)]
pub mod supervisor;

#[cfg(unix)]
pub use hub::{Client, Hub};
pub use hub::{TestHome, without_logins};
