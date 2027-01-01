//! Only the operator answers: `eawf question reply` in a session that
//! `CLAUDECODE` or `CODEX_THREAD_ID` marks is refused before the hub is
//! called, whatever it answers and however.
#![cfg(unix)]

use std::io::ErrorKind;
use std::os::unix::net::UnixListener;

use eawf_layout::Endpoint;
use eawf_testkit::TestHome;

use super::plan_answer::{SESSIONS, TestResult, World, document, eawf, first_plan, fork, text};

/// The values a session's variable may have; a variable that is set marks a
/// session, an empty one too.
const VALUES: [&str; 3] = ["1", "0", ""];

/// Every form of a reply to `key`, one this build does not run included.
fn replies(key: &str) -> Vec<Vec<&str>> {
    let reply = |rest: &[&'static str]| {
        let mut words = vec!["--json", "question", "reply", key];
        words.extend_from_slice(rest);
        words
    };
    vec![
        reply(&["--pick", "approve"]),
        reply(&["--pick", "a", "--note", "why"]),
        reply(&["--all-recommended"]),
        reply(&["--add", "mine"]),
        reply(&[]),
    ]
}

#[test]
fn reply_operator_only_leaves_a_plan_and_a_fork_question_waiting() -> TestResult {
    let world = World::new()?;
    world.submit(&first_plan())?;
    world.ask(&[fork("ACT-0001", "single")])?;
    let before = world.records()?;
    for variable in SESSIONS {
        for key in ["ACT-0001", "ACT-0002", "QSET-0002"] {
            for args in replies(key) {
                let session = Some((variable, "1"));
                let output = eawf(world.hub.home(), &world.repo.main_root, &args, session)?;
                assert_eq!(output.status.code(), Some(2), "{args:?}: {}", text(&output));
                let error = &document(&output)?["errors"][0];
                assert_eq!(error["code"], "operator_identity_refused", "{args:?}");
            }
        }
    }
    assert_eq!(world.records()?, before);
    for key in ["ACT-0001", "ACT-0002"] {
        assert_eq!(world.question_status(key)?, "WAITING", "{key}");
    }

    // An agent may still cite the answer, and is told who gives it.
    let session = Some((SESSIONS[0], "1"));
    let args = ["--json", "plan", "approve", "PRV-0001"];
    let output = eawf(world.hub.home(), &world.repo.main_root, &args, session)?;
    assert_eq!(output.status.code(), Some(6), "{}", text(&output));

    // The same words from a plain terminal reach the hub.
    world.ok(&["question", "reply", "ACT-0002", "--pick", "a"])?;
    assert_eq!(world.question_status("ACT-0002")?, "SEALED");
    Ok(())
}

#[test]
fn reply_operator_only_sends_the_hub_no_request() -> TestResult {
    let home = TestHome::new()?;
    let Endpoint::Socket(socket) = &home.roots().endpoint else {
        return Err("a test home has a socket".into());
    };
    if let Some(folder) = socket.parent() {
        std::fs::create_dir_all(folder)?;
    }
    let listener = UnixListener::bind(socket)?;
    listener.set_nonblocking(true)?;
    let folder = tempfile::tempdir()?;
    for variable in SESSIONS {
        for value in VALUES {
            for args in replies("ACT-0001") {
                let output = eawf(&home, folder.path(), &args, Some((variable, value)))?;
                let said = text(&output);
                assert_eq!(
                    output.status.code(),
                    Some(2),
                    "{variable}={value:?} {args:?}: {said}"
                );
                assert!(said.contains(variable), "{said}");
            }
        }
    }
    let connected = listener.accept().map(drop).map_err(|error| error.kind());
    assert_eq!(connected, Err(ErrorKind::WouldBlock), "the hub was called");
    Ok(())
}
