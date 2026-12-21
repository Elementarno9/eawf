//! Check 1, cold bind: with registered repositories, the time from the
//! exec of `eawfd` to the first connection it accepts.

use std::io;
use std::time::{Duration, Instant};

use super::{Daemon, Row, fixtures, init_repos, millis};
use crate::TestHome;

/// The check number.
pub const CHECK: u8 = 1;

/// The pinned threshold.
pub const THRESHOLD: &str = "cold bind under 100 ms";

/// The registered repositories the spec measures with.
pub const REPOS: usize = 10;

/// The bind time the check must stay under.
const LIMIT: Duration = Duration::from_millis(100);

/// One cold start of the hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColdBind {
    /// The repositories registered when the hub started.
    pub repos: usize,
    /// From the exec of `eawfd` to the first accepted connection.
    pub bind: Duration,
}

/// Registers `repos` fresh repositories through a first hub, shuts it
/// down, then times the exec of a second hub in the same home to its
/// first accepted connection.
///
/// # Errors
///
/// Returns the error of a fixture step, a hub that exits or misses its
/// start wait, and a registration the hub refuses.
pub fn measure(repos: usize) -> io::Result<ColdBind> {
    let home = TestHome::new()?;
    let parent = fixtures()?;
    let mut setup = Daemon::start(&home)?;
    let mut client = setup.ready()?;
    init_repos(&mut client, parent.path(), repos)?;
    setup.shutdown(&mut client)?;

    let exec = Instant::now();
    let mut hub = Daemon::start(&home)?;
    hub.first_connect()?;
    Ok(ColdBind {
        repos,
        bind: exec.elapsed(),
    })
}

/// Judges `measured`: a pass needs at least [`REPOS`] registered
/// repositories and a bind under 100 ms.
#[must_use]
pub fn row(measured: &ColdBind) -> Row {
    Row {
        check: CHECK,
        threshold: THRESHOLD,
        measured: format!(
            "first connect {:.1} ms after exec with {} registered repositories",
            millis(measured.bind),
            measured.repos
        ),
        pass: measured.repos >= REPOS && measured.bind < LIMIT,
    }
}
