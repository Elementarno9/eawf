//! The Windows calls behind the jail, the folder permissions and the
//! start of a detached process: the window station, job objects, access
//! control lists and handle inheritance.

pub mod acl;
pub mod inherit;
pub mod job;
pub mod session;
