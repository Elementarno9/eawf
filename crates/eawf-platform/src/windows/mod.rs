//! The Windows calls behind the jail, the folder permissions and the
//! start of a detached process: the window station, job objects, access
//! control lists, handle inheritance and the waits on a socket.

pub mod acl;
pub mod inherit;
pub mod job;
pub mod session;
pub mod socket;
