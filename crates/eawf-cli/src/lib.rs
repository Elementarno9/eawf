//! The library of the `eawf` command line: the blocking hub client, the
//! output envelope with the error format and exit statuses, the typed
//! decode of every operation result, and the `eawf setup` checklist.

pub mod client;
pub mod decode;
pub mod output;
pub mod setup;
