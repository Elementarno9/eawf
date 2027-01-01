//! Worker Runs: launching a provider's worker in its jail, speaking the
//! worker protocol with it and classifying how it ended.

pub mod claude_sdk;
pub mod cli;
pub mod codex;
pub(crate) mod error_output;
pub mod exit;
pub mod guard;
pub mod login;
pub mod packet;
pub(crate) mod report_schema;
pub mod sdk_folder;
pub mod supervise;
pub(crate) mod task_status;
pub(crate) mod usage;
