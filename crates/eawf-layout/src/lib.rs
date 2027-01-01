//! Every `.ea` path and every per-user path, and the selection of the
//! instance they belong to. Standard library only, so the hook binary can
//! link it.

pub mod civil;
mod classify;
mod env;
mod instance;
pub mod lint;
mod paths;
pub mod process;
mod repo;
mod route;
mod slash;
mod token;
mod user;

pub use classify::{PathClass, classify};
pub use env::Env;
pub use instance::{Instance, InstanceError};
pub use paths::{
    CacheFile, CacheKind, GITATTRIBUTES_BLOCK, GITIGNORE_BLOCK, LocalKind, RuntimeFile,
    RuntimeKind, evidence_file_name, private_file_options,
};
pub use repo::{Class, DiscoverError, Repo};
pub use route::{
    BUILD_INSTANCE, Hop, INSTANCE_FILE, Installed, Owner, ROUTED_VAR, Route, Selection,
    TEST_INSTANCE, read_owner, route, select,
};
pub use slash::{NotRelative, slash};
pub use token::{CommittedWriter, Verb};
pub use user::{
    Endpoint, HomeNotFound, Pipe, SOCKET_PATH_LIMIT, SocketAccess, SocketConnectError,
    SocketFolderError, SocketFolderFault, System, User, UserRoots, run_socket,
};
#[cfg(unix)]
pub use user::{SocketFolderReading, connect_socket, connect_socket_with, private_socket_folder};
