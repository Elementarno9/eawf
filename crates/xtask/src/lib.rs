//! Repository tasks behind `cargo xtask`. Each verb lives in its own module
//! with an `Args` type and a `run` function, so the binary stays a thin
//! dispatcher and the integration tests can call a verb's logic directly.

pub mod affected;
pub mod buildenv;
pub mod codex_types;
pub mod deps;
pub mod ledger;
pub mod perf;
pub mod quarantine;
pub mod release_facts;
pub mod scan;
pub mod size;
