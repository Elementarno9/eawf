//! Runs the `git` program: worktrees, commits made for workers, cherry-pick,
//! squash, rebind, and trailer and branch checks.
//!
//! Every call goes through one private constructor that closes standard
//! input, so no call waits on a prompt, and none passes `--force`.

pub mod commit;
pub mod repo;
mod run;
pub mod worktree;

pub use run::GitError;
