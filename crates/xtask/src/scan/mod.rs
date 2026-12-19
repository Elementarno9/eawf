//! `cargo xtask scan`: the identity gate over commit and tag addresses and
//! the leak scan for personal emails, absolute paths and hostnames in
//! tracked files. A finding names where, never what: the matched text is
//! the leak itself, so printing it would copy it into CI logs.

mod detect;
mod git;

use std::collections::BTreeSet;
use std::fmt;
use std::process::ExitCode;

use anyhow::Result;
use clap::ValueEnum;

use detect::{DenyList, Detector};
use git::Scope;

/// The environment variable holding the comma list of sha256 digests of
/// lowercase tokens to report as hostnames. CI fills it from a repository
/// secret, so a bare machine name is caught without being written down.
const DENY_ENV: &str = "EAWF_LEAK_DENY_SHA256";

/// A line holding this marker is skipped by the leak scan.
const ALLOW_MARKER: &str = "eawf: allow-leak";

/// Arguments of `cargo xtask scan`.
#[derive(Debug, clap::Args)]
#[command(group(
    clap::ArgGroup::new("mode")
        .required(true)
        .args(["base", "all", "staged"])
))]
pub struct Args {
    /// Start of the range: identities of the commits base..head and of the
    /// tags pointing at them, and the files changed in base...head.
    #[arg(long, value_name = "SHA", requires = "head")]
    base: Option<String>,
    /// End of the range; the changed files are read as they are at head.
    #[arg(long, value_name = "SHA", requires = "base")]
    head: Option<String>,
    /// Every commit and tag of every ref, and every tracked file.
    #[arg(long)]
    all: bool,
    /// The files staged for the next commit, as pre-commit runs it.
    #[arg(long)]
    staged: bool,
    /// Report only these kinds, as a comma list; every kind by default.
    #[arg(long, value_name = "KINDS", value_delimiter = ',')]
    only: Vec<Kind>,
}

/// What a finding is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, ValueEnum)]
#[value(rename_all = "snake_case")]
enum Kind {
    PersonalEmail,
    AbsolutePath,
    Hostname,
    Identity,
}

impl Kind {
    /// The name printed in a finding and accepted by `--only`.
    fn name(self) -> &'static str {
        match self {
            Self::PersonalEmail => "personal_email",
            Self::AbsolutePath => "absolute_path",
            Self::Hostname => "hostname",
            Self::Identity => "identity",
        }
    }
}

/// One finding, printed as `<path>:<line>: <kind>` or `<object>: identity`.
#[derive(Debug, PartialEq, Eq)]
enum Finding {
    Line {
        path: String,
        line: usize,
        kind: Kind,
    },
    Identity {
        object: String,
    },
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Line { path, line, kind } => write!(f, "{path}:{line}: {}", kind.name()),
            Self::Identity { object } => write!(f, "{object}: {}", Kind::Identity.name()),
        }
    }
}

/// Runs `cargo xtask scan` in the repository of the working directory.
///
/// Prints each finding on standard output and any error on standard error.
///
/// Returns exit status 0 when nothing is found, 1 when anything is, and 2
/// for a usage error: a revision git cannot resolve, a malformed
/// `EAWF_LEAK_DENY_SHA256`, or a git call that fails.
pub fn run(args: Args) -> ExitCode {
    match scan(&args) {
        Ok(findings) => {
            for finding in &findings {
                println!("{finding}");
            }
            ExitCode::from(u8::from(!findings.is_empty()))
        }
        Err(error) => {
            eprintln!("scan: {error:#}");
            ExitCode::from(2)
        }
    }
}

/// Collects the findings of every requested kind: identities first, then
/// file lines in git's path order.
fn scan(args: &Args) -> Result<Vec<Finding>> {
    let kinds: BTreeSet<Kind> = if args.only.is_empty() {
        Kind::value_variants().iter().copied().collect()
    } else {
        args.only.iter().copied().collect()
    };
    let deny = DenyList::parse(std::env::var(DENY_ENV).ok().as_deref())?;
    let detector = Detector::new(deny)?;
    let scope = match (&args.base, &args.head) {
        (Some(base), Some(head)) => Scope::Range { base, head },
        _ if args.all => Scope::All,
        _ => Scope::Staged,
    };

    let mut findings = Vec::new();
    if kinds.contains(&Kind::Identity) {
        for identity in git::identities(&scope)? {
            if !identity.emails.iter().all(|email| {
                detector.is_allowed_identity(email) || (identity.is_tag && email.is_empty())
            }) {
                findings.push(Finding::Identity {
                    object: identity.object,
                });
            }
        }
    }
    if kinds.iter().any(|kind| *kind != Kind::Identity) {
        for file in git::files(&scope)? {
            for (index, line) in file.text.lines().enumerate() {
                if line.contains(ALLOW_MARKER) {
                    continue;
                }
                for kind in detector.kinds_in(line) {
                    if kinds.contains(&kind) {
                        findings.push(Finding::Line {
                            path: file.path.clone(),
                            line: index + 1,
                            kind,
                        });
                    }
                }
            }
        }
    }
    Ok(findings)
}
