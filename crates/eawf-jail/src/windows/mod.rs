//! The MXC ProcessContainer back end on Windows. Rendering the container
//! request, classifying the backend probe, deciding on the hub's session
//! and the order and limits of a container start are plain code that
//! builds and is tested on every platform; only the platform calls in
//! spawn are Windows code.

pub mod probe;
pub mod request;
pub mod session;
pub mod spawn;
