//! Every `.ea` path and every per-user path, and the selection of the
//! instance they belong to. Standard library only, so the hook binary can
//! link it.

mod classify;
mod env;
mod instance;
pub mod lint;
mod paths;
pub mod process;
mod repo;
mod token;
mod user;

pub use classify::{PathClass, classify};
pub use env::Env;
pub use instance::{Instance, InstanceError};
pub use paths::{
    CacheFile, CacheKind, GITATTRIBUTES_BLOCK, GITIGNORE_BLOCK, LocalKind, RuntimeFile,
    RuntimeKind, private_file_options,
};
pub use repo::{Class, DiscoverError, Repo};
pub use token::{CommittedWriter, Verb};
pub use user::{Endpoint, HomeNotFound, Pipe, System, User, UserRoots};
