//! Check 2, ready with a cold page cache: the files of the measured tree
//! are evicted from the page cache, then the time runs from the exec of
//! `eawfd` until a read of that tree has answered and `daemon.ping`
//! answers ready.

use std::io;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use eawf_platform::evict::evict_tree;
use eawf_store::import::shadow::ShadowFolders;

use super::{Daemon, Row, append, fixtures, init_repos, millis, ping, read};
use crate::TestHome;

/// The check number.
pub const CHECK: u8 = 2;

/// The pinned threshold.
pub const THRESHOLD: &str = "ready under 1 s with the page cache evicted";

/// The records of the generated fixture a probe binary measures when no
/// shadow import is given.
pub const RECORDS: usize = 500;

/// The variable that names a shadow import to measure instead of the
/// generated fixture.
pub const TREE_VAR: &str = "EAWF_PERF_TREE";

/// The ready time the check must stay under.
const LIMIT: Duration = Duration::from_secs(1);

/// The tree a run measures.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tree {
    /// A shadow import: a converted tree whose folder is named after its
    /// project code, served read-only from the test home's shadow folder,
    /// which links to it.
    Shadow(PathBuf),
    /// A repository created through `repo.init` and given this many
    /// records through `domain.record.append`.
    Generated {
        /// The records appended.
        records: usize,
    },
}

/// One cold start of the hub on an evicted tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ready {
    /// What tree was measured, in words.
    pub tree: String,
    /// The files whose page cache was dropped.
    pub evicted: usize,
    /// From the exec of `eawfd` to the ready answer after the tree's read.
    pub ready: Duration,
}

/// Prepares `tree` in a fresh home, evicts its files from the page cache
/// and times a cold hub until it has served the tree and answers ready.
///
/// # Errors
///
/// Returns the error of a fixture step or of the eviction, a hub that
/// exits or misses its start wait, and a read the hub refuses.
pub fn measure(tree: &Tree) -> io::Result<Ready> {
    let home = TestHome::new()?;
    let parent = fixtures()?;
    let (described, served, evicted) = match tree {
        Tree::Shadow(folder) => {
            let code = folder
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or_else(|| io::Error::other("a shadow import is named after its code"))?;
            let live = ShadowFolders::new(&home.roots().hub_home, code).live;
            if let Some(shadows) = live.parent() {
                std::fs::create_dir_all(shadows)?;
            }
            std::os::unix::fs::symlink(folder, &live)?;
            (format!("shadow import {code}"), live, evict_tree(folder)?)
        }
        Tree::Generated { records } => {
            let mut setup = Daemon::start(&home)?;
            let mut client = setup.ready()?;
            let repos = init_repos(&mut client, parent.path(), 1)?;
            let repo = repos
                .into_iter()
                .next()
                .ok_or_else(|| io::Error::other("one repository was created"))?;
            for number in 0..*records {
                append(&mut client, &repo, format!("perf-c2-{number}"))?;
            }
            setup.shutdown(&mut client)?;
            let evicted = evict_tree(&repo)?;
            (
                format!("generated fixture of {records} records"),
                repo,
                evicted,
            )
        }
    };

    let exec = Instant::now();
    let mut hub = Daemon::start(&home)?;
    let mut client = hub.first_connect()?;
    read(&mut client, &served)?;
    hub.wait_for("answer ready", |_| {
        ping(&mut client)
            .ok()
            .filter(|state| state == "ready")
            .map(drop)
    })?;
    Ok(Ready {
        tree: described,
        evicted,
        ready: exec.elapsed(),
    })
}

/// Judges `measured`: a pass needs at least one evicted file and ready
/// under 1 s.
#[must_use]
pub fn row(measured: &Ready) -> Row {
    Row {
        check: CHECK,
        threshold: THRESHOLD,
        measured: format!(
            "ready {:.1} ms after exec, {} files evicted, {}",
            millis(measured.ready),
            measured.evicted,
            measured.tree
        ),
        pass: measured.evicted > 0 && measured.ready < LIMIT,
    }
}
