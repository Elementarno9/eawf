//! The hub daemon: the RPC server, the per-repository writer, the
//! scheduler, worker supervision and the budget interlock.

pub mod boot;
pub mod budget;
pub mod bus;
pub mod cache;
pub mod diagnostics;
pub mod git_observer;
pub mod idempotency;
pub mod index;
pub mod instance;
pub mod jail;
pub mod journal;
pub mod jsonrpc;
pub mod notice;
pub mod ops;
pub mod ownership;
pub mod recovery;
pub mod registry;
pub mod repo_state;
pub mod resolve;
pub mod route;
pub mod routes;
pub mod runtime;
pub mod scheduler;
pub mod server;
pub mod shadow;
pub mod snapshot;
pub mod transport;
pub mod watcher;
pub mod worker;
pub mod writer;
