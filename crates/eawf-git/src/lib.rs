//! Runs the `git` program: worktrees, commits made for workers, cherry-pick,
//! squash, rebind, and trailer and branch checks.
//!
//! Every call goes through one private constructor that closes standard
//! input, so no call waits on a prompt, and none passes `--force`.

mod closed;
pub mod commit;
mod hold;
pub mod land;
pub mod repo;
mod run;
pub mod worktree;

pub use closed::{add, closed, os_name};
pub use hold::{Hold, hold};
pub use run::{CALL_LIMIT, GitError};
