//! Every child process the shipped crates start goes through
//! `eawf_layout::process::command`, which opens no console window on
//! Windows. The scan reads the production code of those crates and
//! reports any other place that creates a command.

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
const TEST_ONLY: &str = "#[cfg(test)]";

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
    let mut found = Vec::new();
    for name in SCANNED {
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
                if relative != BUILDER && call.is_match(&production_code(&text)) {
                    found.push(relative);
                }
            }
        }
    }
    found.sort();
    Ok(found)
}

/// Returns `text` without its comment lines and without each item marked
/// test-only, cut from the attribute through the item's closing brace.
///
/// Braces are counted without regard to string literals, which is enough
/// for the test modules of this workspace; a miscount can only hide code
/// after a test module, never report a call that is not there.
fn production_code(text: &str) -> String {
    let code: String = text
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .flat_map(|line| [line, "\n"])
        .collect();
    let mut kept = String::new();
    let mut rest = code.as_str();
    while let Some(start) = rest.find(TEST_ONLY) {
        kept.push_str(&rest[..start]);
        let item = &rest[start..];
        let end = match (item.find('{'), item.find(';')) {
            (Some(open), semicolon) if semicolon.is_none_or(|semi| open < semi) => {
                closing_brace(item, open).map_or(item.len(), |close| close + 1)
            }
            (_, Some(semi)) => semi + 1,
            (_, None) => item.len(),
        };
        rest = &item[end..];
    }
    kept.push_str(rest);
    kept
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

#[test]
fn child_processes_use_the_no_window_builder_scan_skips_test_items_and_comments() {
    let text = "// Command::new in a comment\n\
                fn f() {}\n\
                #[cfg(test)]\n\
                mod tests { fn g() { if true { std::process::Command::new(\"git\"); } } }\n\
                #[cfg(test)]\n\
                use std::process::Command;\n\
                fn h() {}\n";
    assert_eq!(production_code(text), "fn f() {}\n\n\nfn h() {}\n");
}

#[test]
fn child_processes_use_the_no_window_builder_scan_drops_an_unclosed_test_item_to_the_end() {
    assert_eq!(production_code("#[cfg(test)]\nmod tests {\n"), "");
    assert_eq!(production_code(""), "");
}
