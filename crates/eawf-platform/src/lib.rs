//! Operating system calls the standard library does not offer. The only
//! crate that calls `windows-sys`, and so the only crate whose lints let a
//! single item opt out of the workspace ban on unchecked code.

pub mod acl;
pub mod activation;
pub mod alloc;
pub mod append;
pub mod evict;
#[cfg(unix)]
pub mod folder;
pub mod memory;
pub mod pipe;
#[cfg(unix)]
pub mod process;
pub mod read;
pub mod replace;
pub mod secret_input;
pub mod sid;
pub mod supervisor;
pub mod tree;
pub mod watch;
#[cfg(windows)]
pub mod windows;
