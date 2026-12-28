//! The per-Run egress proxy, the jail's only way out, which decides each
//! host by its class.
//!
//! The proxy speaks HTTP `CONNECT` on one endpoint per Run. It
//! canonicalises the requested host, refuses local and metadata addresses
//! and the host of `origin`, then lets the host's class decide under the
//! Run's activity and profile. An allowed request becomes a tunnel that
//! copies bytes without reading them: the proxy holds no certificate and
//! no key, and TLS runs end to end. A refused request gets status 403 with
//! the header `X-Eawf-Denial: <rule_id> host=<host>`. Every decision
//! reaches the Run's decision record before the client sees its answer, and
//! an allow before the proxy connects to the host: one that could not be
//! recorded gets the 403 too, with the reason as its body. An allowed host
//! that cannot be reached, or does not answer in time, gets status 502.

mod connect;
pub mod host;
pub mod rules;
pub mod server;
#[cfg(test)]
mod tests;
