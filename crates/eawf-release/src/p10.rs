//! Release preflight check P10: the six documents an outside user reads
//! before the first install.
//!
//! Each document is checked by one fixed test on its text, so a release can
//! never be drafted from a commit that lacks the licence, the vulnerability
//! channel, the telemetry statement, the uninstall steps, a limitations page
//! reviewed for this version or the contributor guide.

use std::fmt;
use std::io;
use std::path::Path;

use crate::version::ReleaseVersion;

/// The telemetry statement `docs/security.md` must contain byte for byte.
pub const TELEMETRY_STATEMENT: &str = "Eä records telemetry on your machine only. It has no export endpoint and sends nothing to its authors. Telemetry records carry identifiers, counts, durations and outcomes, never prompts, responses, tool arguments, command lines or file contents. Run transcripts stay in local files for 30 days. Text leaves your machine only when you ask reflect to fill titles, and when an agent provider you configured receives what a Run sends it.";

/// One document item of check P10, numbered as the release precondition
/// numbers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Item {
    /// Item 1, `LICENSE`: the MIT licence.
    License,
    /// Item 2, `SECURITY.md`: private vulnerability reporting as the only
    /// channel.
    SecurityPolicy,
    /// Item 3, `docs/security.md`: the telemetry statement.
    SecurityDoc,
    /// Item 4, `docs/install.md`: the uninstall section.
    InstallDoc,
    /// Item 5, `docs/limitations.md`: reviewed for the release version.
    Limitations,
    /// Item 6, `CONTRIBUTING.md`: the workspace commands.
    Contributing,
}

impl Item {
    fn number(self) -> u8 {
        match self {
            Self::License => 1,
            Self::SecurityPolicy => 2,
            Self::SecurityDoc => 3,
            Self::InstallDoc => 4,
            Self::Limitations => 5,
            Self::Contributing => 6,
        }
    }

    fn path(self) -> &'static str {
        match self {
            Self::License => "LICENSE",
            Self::SecurityPolicy => "SECURITY.md",
            Self::SecurityDoc => "docs/security.md",
            Self::InstallDoc => "docs/install.md",
            Self::Limitations => "docs/limitations.md",
            Self::Contributing => "CONTRIBUTING.md",
        }
    }
}

impl fmt::Display for Item {
    /// Writes `item <n> (<path>)`, for example `item 4 (docs/install.md)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "item {} ({})", self.number(), self.path())
    }
}

/// The first P10 item that does not hold. Every message names its item.
#[derive(Debug, thiserror::Error)]
pub enum P10Error {
    /// The item's file is missing or is not UTF-8 text.
    #[error("p10_unreadable: {item}: {source}")]
    Unreadable {
        /// The item whose file could not be read.
        item: Item,
        /// The read error.
        #[source]
        source: io::Error,
    },
    /// The first line of `LICENSE` is not `MIT License`.
    #[error("p10_license_not_mit: {}: first line is {first_line:?}", Item::License)]
    LicenseNotMit {
        /// The first line as found, empty for an empty file.
        first_line: String,
    },
    /// `SECURITY.md` does not link private vulnerability reporting.
    #[error(
        "p10_advisory_link_missing: {}: no /security/advisories/new link",
        Item::SecurityPolicy
    )]
    AdvisoryLinkMissing,
    /// `SECURITY.md` has an `@` outside code spans, which is how an e-mail
    /// address offered as a second channel shows.
    #[error(
        "p10_address_in_prose: {}: line {line} has an @ outside code spans",
        Item::SecurityPolicy
    )]
    AddressInProse {
        /// The 1-based line number of the first such line.
        line: usize,
    },
    /// `docs/security.md` lacks the telemetry statement byte for byte.
    #[error(
        "p10_telemetry_statement_missing: {}: the telemetry statement does not occur byte for byte",
        Item::SecurityDoc
    )]
    TelemetryStatementMissing,
    /// `docs/install.md` has no line `## Uninstall`.
    #[error("p10_uninstall_missing: {}: no line ## Uninstall", Item::InstallDoc)]
    UninstallMissing,
    /// The first line of `docs/limitations.md` is not `Reviewed for
    /// <version>` with the release version.
    #[error(
        "p10_limitations_not_reviewed: {}: first line is {first_line:?}, expected {expected:?}",
        Item::Limitations
    )]
    LimitationsNotReviewed {
        /// The line the release version requires.
        expected: String,
        /// The first line as found, empty for an empty file.
        first_line: String,
    },
    /// `CONTRIBUTING.md` lacks one of the required command texts.
    #[error("p10_contributing_incomplete: {}: no {text:?}", Item::Contributing)]
    ContributingIncomplete {
        /// The required text that does not occur.
        text: &'static str,
    },
}

impl P10Error {
    /// The item that failed.
    #[must_use]
    pub fn item(&self) -> Item {
        match self {
            Self::Unreadable { item, .. } => *item,
            Self::LicenseNotMit { .. } => Item::License,
            Self::AdvisoryLinkMissing | Self::AddressInProse { .. } => Item::SecurityPolicy,
            Self::TelemetryStatementMissing => Item::SecurityDoc,
            Self::UninstallMissing => Item::InstallDoc,
            Self::LimitationsNotReviewed { .. } => Item::Limitations,
            Self::ContributingIncomplete { .. } => Item::Contributing,
        }
    }
}

/// Checks items 1 to 6 of P10 on the tree rooted at `root`, in item order.
///
/// `root` is the top folder of a checkout or an extracted tree of the
/// released commit; `version` is the workspace version at that commit, which
/// the limitations page must name.
///
/// # Errors
///
/// The [`P10Error`] of the first item that does not hold; its
/// [`P10Error::item`] names the item.
pub fn check(root: &Path, version: &ReleaseVersion) -> Result<(), P10Error> {
    let license = read(root, Item::License)?;
    let heading = first_line(&license);
    if heading != "MIT License" {
        return Err(P10Error::LicenseNotMit {
            first_line: heading.to_owned(),
        });
    }

    let policy = read(root, Item::SecurityPolicy)?;
    if !policy.contains("/security/advisories/new") {
        return Err(P10Error::AdvisoryLinkMissing);
    }
    if let Some(line) = first_line_with_prose_at(&policy) {
        return Err(P10Error::AddressInProse { line });
    }

    if !read(root, Item::SecurityDoc)?.contains(TELEMETRY_STATEMENT) {
        return Err(P10Error::TelemetryStatementMissing);
    }

    if !read(root, Item::InstallDoc)?
        .lines()
        .any(|line| line == "## Uninstall")
    {
        return Err(P10Error::UninstallMissing);
    }

    let limitations = read(root, Item::Limitations)?;
    let expected = format!("Reviewed for {version}");
    let review = first_line(&limitations);
    if review != expected {
        return Err(P10Error::LimitationsNotReviewed {
            expected,
            first_line: review.to_owned(),
        });
    }

    let contributing = read(root, Item::Contributing)?;
    for text in ["cargo xtask", "just test"] {
        if !contributing.contains(text) {
            return Err(P10Error::ContributingIncomplete { text });
        }
    }
    Ok(())
}

fn read(root: &Path, item: Item) -> Result<String, P10Error> {
    std::fs::read_to_string(root.join(item.path()))
        .map_err(|source| P10Error::Unreadable { item, source })
}

fn first_line(text: &str) -> &str {
    text.lines().next().unwrap_or_default()
}

/// The 1-based number of the first line with an `@` in prose: outside fenced
/// code blocks and outside inline code spans. A span is closed by a backtick
/// run of the same length on the same line; an unclosed run is prose, as in
/// CommonMark.
fn first_line_with_prose_at(text: &str) -> Option<usize> {
    let mut fence: Option<char> = None;
    for (index, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        let marker = if trimmed.starts_with("```") {
            Some('`')
        } else if trimmed.starts_with("~~~") {
            Some('~')
        } else {
            None
        };
        match (fence, marker) {
            (Some(open), Some(mark)) if open == mark => fence = None,
            (Some(_), _) => {}
            (None, Some(mark)) => fence = Some(mark),
            (None, None) => {
                if prose_outside_code_spans(line).contains('@') {
                    return Some(index + 1);
                }
            }
        }
    }
    None
}

fn prose_outside_code_spans(line: &str) -> String {
    let mut prose = String::new();
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        prose.push_str(&rest[..start]);
        let run = backtick_run(&rest[start..]);
        let after = &rest[start + run..];
        match closing_run(after, run) {
            Some(end) => rest = &after[end + run..],
            None => {
                prose.push_str(&rest[start..start + run]);
                rest = after;
            }
        }
    }
    prose.push_str(rest);
    prose
}

fn backtick_run(text: &str) -> usize {
    text.len() - text.trim_start_matches('`').len()
}

fn closing_run(text: &str, run: usize) -> Option<usize> {
    let mut offset = 0;
    while let Some(found) = text[offset..].find('`') {
        let at = offset + found;
        let length = backtick_run(&text[at..]);
        if length == run {
            return Some(at);
        }
        offset = at + length;
    }
    None
}
