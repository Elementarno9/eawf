//! The MXC ProcessContainer back end on Windows. Rendering the container
//! request, classifying the backend probe and deciding on the hub's
//! session are plain code that builds and is tested on every platform;
//! only spawning the container is Windows code.

pub mod probe;
pub mod request;
pub mod session;
#[cfg(windows)]
pub mod spawn;
