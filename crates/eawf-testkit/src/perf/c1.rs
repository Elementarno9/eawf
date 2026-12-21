//! Check 1, cold bind: with registered repositories, the time from the
//! exec of `eawfd` to the first connection it accepts. A shadow import is
//! never registered, so one given is served beside the registered ones and
//! opened only once the bind is timed.

use std::io;
use std::time::{Duration, Instant};

use eawf_store::registry::Registry;

use super::{Daemon, Opened, Repos, Row, Shadow, fixtures, millis, served};
use crate::TestHome;

/// The check number.
pub const CHECK: u8 = 1;

/// The pinned threshold.
pub const THRESHOLD: &str = "cold bind under 100 ms";

/// The registered repositories the spec measures with.
pub const REPOS: usize = 10;

/// The bind time the check must stay under.
const LIMIT: Duration = Duration::from_millis(100);

/// The hub's registry file in its home.
const REGISTRY_FILE: &str = "registry.json";

/// One cold start of the hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColdBind {
    /// The project codes the hub's registry held when it started.
    pub registered: Vec<String>,
    /// From the exec of `eawfd` to the first accepted connection.
    pub bind: Duration,
    /// The shadow import served beside them, opened once the bind was
    /// timed.
    pub shadow: Option<Opened>,
}

/// Registers `repos` fresh repositories through a first hub, with
/// `shadow` linked beside them when given, shuts it down, reads the
/// registry, then times the exec of a second hub in the same home to its
/// first accepted connection, on which the shadow import is then opened.
///
/// # Errors
///
/// Returns the error of a fixture step, a hub that exits or misses its
/// start wait, a registry that cannot be read, and a registration or
/// shadow read the hub refuses.
pub fn measure(repos: usize, shadow: Option<&Shadow>) -> io::Result<ColdBind> {
    let home = TestHome::new()?;
    let parent = fixtures()?;
    let mut setup = Daemon::start(&home)?;
    let mut client = setup.ready()?;
    // The shadow import counts among the repositories `Repos` serves but is
    // never registered, so it comes on top of the `repos` registered ones.
    let count = repos + usize::from(shadow.is_some());
    let served_repos = Repos::create(&mut client, &home, parent.path(), count, shadow)?;
    setup.shutdown(&mut client)?;
    let registered = Registry::read(&home.roots().hub_home.join(REGISTRY_FILE))
        .map_err(io::Error::other)?
        .repos
        .into_keys()
        .collect();

    let exec = Instant::now();
    let mut hub = Daemon::start(&home)?;
    let mut client = hub.first_connect()?;
    let bind = exec.elapsed();
    Ok(ColdBind {
        registered,
        bind,
        shadow: served_repos.open_shadow(&mut client)?,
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
            "first connect {:.1} ms after exec with {} registered repositories{}",
            millis(measured.bind),
            measured.registered.len(),
            served(measured.shadow.as_ref())
        ),
        pass: measured.registered.len() >= REPOS && measured.bind < LIMIT,
    }
}
