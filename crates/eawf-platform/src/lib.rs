//! Operating system calls the standard library does not offer. The only
//! crate that calls `windows-sys`, and so the only crate whose lints let a
//! single item opt out of the workspace ban on unchecked code.

pub mod acl;
pub mod activation;
pub mod alloc;
pub mod evict;
pub mod memory;
pub mod pipe;
#[cfg(unix)]
pub mod process;
pub mod sid;
pub mod supervisor;
pub mod watch;
#[cfg(windows)]
pub mod windows;
