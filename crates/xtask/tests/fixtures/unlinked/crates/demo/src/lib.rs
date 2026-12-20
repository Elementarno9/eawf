//! A crate with one source file no module declares.

pub mod linked;

#[path = "other/renamed.rs"]
mod named;
