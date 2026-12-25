//! Every child process the shipped crates start goes through
//! `eawf_layout::process::command`, which opens no console window on
//! Windows. The scan reads the production code of those crates and
//! reports any other place that creates a command.
//!
//! A second scan holds git to `eawf-git`, whose calls on a worktree start
//! no program a worker could have written there.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use regex::Regex;

/// The crates whose production code the scan reads.
const SCANNED: [&str; 5] = [
    "eawf-layout",
    "eawf-store",
    "eawf-hub",
    "eawf-cli",
    "eawf-hook",
];

/// The builder, relative to `crates`: the one file allowed to create a
/// command.
const BUILDER: &str = "eawf-layout/src/process.rs";

/// The attribute that marks test-only code, which may spawn freely.
const TEST_ONLY: &str = r"#\[cfg\((?:test|all\(test,[^\]]*\))\)\]";

/// The crate that starts git for all the others.
const GIT_CRATE: &str = "eawf-git";

/// The crates that only build, test or measure this repository, which may
/// start git as well.
const TOOLS: [&str; 2] = ["eawf-testkit", "xtask"];

/// The files outside [`GIT_CRATE`] that start git, relative to `crates`.
/// None of them runs a call on a worktree a worker writes that starts
/// another program.
const GIT_ELSEWHERE: [&str; 8] = [
    // `git --version`.
    "eawf-cli/src/setup/git.rs",
    // The branch and remotes of the operator's checkout, for `eawf init`.
    "eawf-cli/src/verbs/init.rs",
    // `rev-parse` and `for-each-ref`, which only read refs.
    "eawf-hub/src/git_observer.rs",
    // The jail's escape rows, which run git inside the jail.
    "eawf-jail-probe/src/windows.rs",
    // The repository the jail's self-test makes.
    "eawf-jail/src/linux.rs",
    // The `rev-parse` that finds the repository of a folder.
    "eawf-layout/src/repo.rs",
    // The release checks, run on the release checkout.
    "eawf-release/src/preflight.rs",
    // The import of eawf 0.7.4 state from the operator's checkout.
    "eawf-store/src/import/git.rs",
];

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

/// Lists, relative to `crates` and with `/` separators, every source file
/// under `src/` of the scanned crates, the builder aside, whose
/// production code creates a command with `Command::new`, whether the
/// standard library's or Tokio's.
///
/// # Errors
///
/// Returns an error when a folder or file cannot be read.
fn bypasses(crates: &Path) -> Result<Vec<String>> {
    let call = Regex::new(r"\bCommand\s*::\s*new\b")?;
    let mut found = calling(crates, &SCANNED, &call)?;
    found.retain(|file| file != BUILDER);
    Ok(found)
}

/// Lists, as [`bypasses`] does, every source file under `src/` of the
/// crates in `crates` other than [`GIT_CRATE`] and [`TOOLS`] whose production code starts
/// git, holds its name in a constant or calls `eawf_git::within`, which
/// starts git with the repository's own programs on.
///
/// # Errors
///
/// Returns an error when a folder or file cannot be read.
fn git_starts(crates: &Path) -> Result<Vec<String>> {
    let call = Regex::new(
        r#"\beawf_git\s*::\s*within\b|\buse\s+eawf_git\s*::\s*\{[^}]*\bwithin\b|\bcommand\s*\(\s*"git(\.exe)?"|\bCommand\s*::\s*new\s*\(\s*"git(\.exe)?"|:\s*&\s*(?:'static\s+)?str\s*=\s*"git(\.exe)?"\s*;"#,
    )?;
    let mut names = Vec::new();
    for entry in fs::read_dir(crates).with_context(|| format!("read {}", crates.display()))? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if name != GIT_CRATE && !TOOLS.contains(&name.as_str()) {
            names.push(name);
        }
    }
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    calling(crates, &names, &call)
}

/// Lists, relative to `crates` and sorted, every source file under `src/`
/// of the crates `names` whose production code `call` matches.
///
/// # Errors
///
/// Returns an error when a folder or file cannot be read.
fn calling(crates: &Path, names: &[&str], call: &Regex) -> Result<Vec<String>> {
    let test_only = Regex::new(TEST_ONLY)?;
    let mut found = Vec::new();
    for name in names {
        let mut queue = vec![crates.join(name).join("src")];
        while let Some(dir) = queue.pop() {
            if !dir.is_dir() {
                continue;
            }
            for entry in fs::read_dir(&dir).with_context(|| format!("read {}", dir.display()))? {
                let path = entry?.path();
                if path.is_dir() {
                    queue.push(path);
                    continue;
                }
                if path.extension().is_none_or(|ext| ext != "rs") {
                    continue;
                }
                let relative = path
                    .strip_prefix(crates)?
                    .components()
                    .map(|part| part.as_os_str().to_string_lossy())
                    .collect::<Vec<_>>()
                    .join("/");
                let text = fs::read_to_string(&path)
                    .with_context(|| format!("read {}", path.display()))?;
                if call.is_match(&production_code(&text, &test_only)) {
                    found.push(relative);
                }
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Returns `text` without its comment lines and without each item
/// `test_only` marks, cut from the attribute through the item's closing
/// brace, or through the comma of a field.
///
/// Braces are counted without regard to string literals, which is enough
/// for the test modules of this workspace; a miscount can only hide code
/// after a test module, never report a call that is not there.
fn production_code(text: &str, test_only: &Regex) -> String {
    let code: String = text
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(|line| [line, "\n"])
        .collect();
    let mut kept = String::new();
    let mut rest = code.as_str();
    while let Some(mark) = test_only.find(rest) {
        kept.push_str(&rest[..mark.start()]);
        let item = &rest[mark.end()..];
        let end = match item_end(item) {
            Some(open) if item.as_bytes()[open] == b'{' => {
                closing_brace(item, open).map_or(item.len(), |close| close + 1)
            }
            Some(end) => end + 1,
            None => item.len(),
        };
        rest = &item[end..];
    }
    kept.push_str(rest);
    kept
}

/// Returns the index of the first brace, semicolon or comma of `item` that
/// stands in no parentheses, brackets or type arguments.
fn item_end(item: &str) -> Option<usize> {
    let mut depth = 0_usize;
    let mut before = b' ';
    for (index, byte) in item.bytes().enumerate() {
        match byte {
            b'(' | b'[' | b'<' => depth += 1,
            b'>' if before == b'-' || before == b'=' => {}
            b')' | b']' | b'>' => depth = depth.saturating_sub(1),
            b'{' | b';' | b',' if depth == 0 => return Some(index),
            _ => {}
        }
        before = byte;
    }
    None
}

/// Returns the index of the brace that closes the one at `open`.
fn closing_brace(text: &str, open: usize) -> Option<usize> {
    let mut depth = 0_usize;
    for (index, byte) in text.bytes().enumerate().skip(open) {
        match byte {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(index);
                }
            }
            _ => {}
        }
    }
    None
}

#[test]
fn child_processes_use_the_no_window_builder() -> Result<()> {
    let crates = workspace_root()?.join("crates");
    assert_eq!(bypasses(&crates)?, Vec::<String>::new());
    Ok(())
}

#[test]
fn child_processes_use_the_no_window_builder_scan_reports_a_direct_call() -> Result<()> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/spawn/crates");
    assert_eq!(
        bypasses(&fixture)?,
        ["eawf-cli/src/lib.rs", "eawf-hub/src/worker.rs"]
    );
    Ok(())
}

/// Fails for a new place that starts git and for an exception no longer
/// needed.
#[test]
fn git_is_started_by_eawf_git_alone() -> Result<()> {
    let crates = workspace_root()?.join("crates");
    assert_eq!(git_starts(&crates)?, GIT_ELSEWHERE);
    Ok(())
}

/// The fixture holds the two calls recovery once saved a worktree with,
/// both of which ran the filters the worker wrote, and a name in a constant.
#[test]
fn git_is_started_by_eawf_git_alone_scan_reports_each_other_way() -> Result<()> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/git-spawn/crates");
    assert_eq!(
        git_starts(&fixture)?,
        [
            "eawf-cli/src/named.rs",
            "eawf-hub/src/recovery.rs",
            "eawf-hub/src/worker/open.rs"
        ]
    );
    Ok(())
}

#[test]
fn child_processes_use_the_no_window_builder_scan_skips_test_items_and_comments() -> Result<()> {
    let test_only = Regex::new(TEST_ONLY)?;
    let text = "// Command::new in a comment\n\
                fn f() {}\n\
                #[cfg(test)]\n\
                mod tests { fn g() { if true { std::process::Command::new(\"git\"); } } }\n\
                #[cfg(test)]\n\
                use std::process::Command;\n\
                fn h() {}\n\
                #[cfg(all(test, target_os = \"linux\"))]\n\
                fn i<A, B>(a: A, b: B) -> u8 { 0 }\n\
                struct S {\n\
                #[cfg(test)]\n\
                field: BTreeMap<u8, u8>,\n\
                kept: u8 }\n";
    assert_eq!(
        production_code(text, &test_only),
        "fn f() {}\n\n\nfn h() {}\n\nstruct S {\n\nkept: u8 }\n"
    );
    Ok(())
}

#[test]
fn child_processes_use_the_no_window_builder_scan_drops_an_unclosed_test_item_to_the_end()
-> Result<()> {
    let test_only = Regex::new(TEST_ONLY)?;
    assert_eq!(
        production_code("#[cfg(test)]\nmod tests {\n", &test_only),
        ""
    );
    assert_eq!(production_code("", &test_only), "");
    Ok(())
}
