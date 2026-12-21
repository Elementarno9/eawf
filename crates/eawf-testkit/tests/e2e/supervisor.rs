//! The socket-activation supervisor: the first connection starts `eawfd`
//! and reaches it, later connections reach it directly, and a supervisor
//! dropped before any connection starts nothing.
#![cfg(unix)]

use std::io;

use eawf_layout::Endpoint;
use eawf_testkit::Client;
use eawf_testkit::supervisor::Supervisor;
use serde_json::json;

#[test]
fn supervisor_starts_the_hub_on_the_first_connection_and_relays_it() -> io::Result<()> {
    let supervisor = Supervisor::start()?;
    let Endpoint::Socket(socket) = supervisor.home().roots().endpoint.clone() else {
        return Err(io::Error::other("a test home always has a socket"));
    };
    assert_eq!(supervisor.hub_pid(), None);
    let mut first = Client::connect(&socket)?;
    let answer = first.call("daemon.ping", &json!({}))?;
    assert_eq!(answer["result"]["state"], "ready", "{answer}");
    assert_eq!(answer["id"], 1, "{answer}");
    assert!(supervisor.hub_pid().is_some());
    let mut later = Client::connect(&socket)?;
    let answer = later.call("daemon.ping", &json!({}))?;
    assert_eq!(answer["result"]["state"], "ready", "{answer}");
    Ok(())
}

#[test]
fn supervisor_dropped_before_any_connection_starts_no_hub() -> io::Result<()> {
    let supervisor = Supervisor::start()?;
    assert_eq!(supervisor.hub_pid(), None);
    drop(supervisor);
    Ok(())
}
