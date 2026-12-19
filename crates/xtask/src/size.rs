//! `cargo xtask size`: reports the non-test Rust line count of each crate
//! against the bottom-up reference figure, so a stage exit report can show
//! how far the rewrite has grown.
//!
//! A counted line is a line of a `.rs` file under a member's `src/` that is
//! not blank and does not start with `//`. The body of every `#[cfg(test)]`
//! module is left out, whether written inline or in its own file, and
//! nothing outside `src/` (tests, benches, examples) is read.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

/// The calibrated bottom-up estimate of the finished rewrite's non-test
/// lines.
const REFERENCE: u64 = 119_000;

/// Arguments of `cargo xtask size`.
#[derive(Debug, clap::Args)]
pub struct Args {
    /// Print the report as one JSON object instead of text.
    #[arg(long)]
    json: bool,
}

/// The part of `cargo metadata --no-deps` the count reads. Cargo owns this
/// format and adds fields between releases, so unknown fields are accepted.
#[derive(Debug, Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Debug, Deserialize)]
struct Package {
    name: String,
    manifest_path: PathBuf,
}

/// The `--json` report.
#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct Report {
    crates: Vec<CrateLines>,
    total: u64,
    reference: u64,
    share: f64,
}

#[derive(Debug, Serialize)]
#[serde(deny_unknown_fields)]
struct CrateLines {
    #[serde(rename = "crate")]
    name: String,
    lines: u64,
}

/// Runs `cargo xtask size` over the Cargo workspace of the current
/// directory.
///
/// Prints one line per crate, sorted by name, then the total against the
/// reference and its share; with `--json` prints
/// `{crates: [{crate, lines}], total, reference, share}` instead.
///
/// Returns exit status 0 after printing the report, or 2 when `cargo
/// metadata` fails or a source file cannot be read; a usage error exits 2
/// from the argument parser.
pub fn run(args: Args) -> ExitCode {
    let printed = report().and_then(|report| {
        if args.json {
            println!("{}", serde_json::to_string(&report)?);
        } else {
            print!("{}", text(&report));
        }
        Ok(())
    });
    match printed {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("size: {error:#}");
            ExitCode::from(2)
        }
    }
}

fn report() -> Result<Report> {
    let mut lines = BTreeMap::new();
    for package in members()? {
        let folder = package
            .manifest_path
            .parent()
            .with_context(|| format!("{} has a folder", package.manifest_path.display()))?;
        lines.insert(package.name, count_crate(&folder.join("src"))?);
    }
    let total = lines.values().sum();
    Ok(Report {
        crates: lines
            .into_iter()
            .map(|(name, lines)| CrateLines { name, lines })
            .collect(),
        total,
        reference: REFERENCE,
        share: share(total),
    })
}

/// The workspace members; `--no-deps` lists only them.
fn members() -> Result<Vec<Package>> {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let output = Command::new(cargo)
        .args(["metadata", "--no-deps", "--format-version", "1"])
        .output()
        .context("start cargo metadata")?;
    ensure!(
        output.status.success(),
        "cargo metadata exited with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim_end()
    );
    let metadata: Metadata =
        serde_json::from_slice(&output.stdout).context("parse the cargo metadata output")?;
    Ok(metadata.packages)
}

/// `total / REFERENCE`, rounded to three decimals. A line count stays far
/// below 2^52, where the cast to f64 is exact.
fn share(total: u64) -> f64 {
    (total as f64 / REFERENCE as f64 * 1000.0).round() / 1000.0
}

fn text(report: &Report) -> String {
    let name_width = report
        .crates
        .iter()
        .map(|entry| entry.name.len())
        .chain(["total".len()])
        .max()
        .unwrap_or_default();
    let number_width = report.total.to_string().len();
    let mut text = String::new();
    for entry in &report.crates {
        text += &format!(
            "{:<name_width$} {:>number_width$}\n",
            entry.name, entry.lines
        );
    }
    text += &format!(
        "{:<name_width$} {:>number_width$} of {} ({:.3})\n",
        "total", report.total, report.reference, report.share
    );
    text
}

/// Counts the lines of every `.rs` file under `src`, leaving out the files
/// of out-of-line test modules and every folder below them.
fn count_crate(src: &Path) -> Result<u64> {
    let mut files = Vec::new();
    rust_files(src, &mut files)?;
    let mut counts = Vec::new();
    let mut excluded = BTreeSet::new();
    for file in files {
        let source =
            fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
        let count = count_source(&source);
        let dir = module_dir(&file);
        for name in &count.test_modules {
            excluded.insert(dir.join(format!("{name}.rs")));
            excluded.insert(dir.join(name));
        }
        counts.push((file, count.lines));
    }
    Ok(counts
        .into_iter()
        .filter(|(file, _)| !excluded.iter().any(|path| file.starts_with(path)))
        .map(|(_, lines)| lines)
        .sum())
}

fn rust_files(folder: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(folder).with_context(|| format!("read {}", folder.display()))? {
        let path = entry?.path();
        if path.is_dir() {
            rust_files(&path, files)?;
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            files.push(path);
        }
    }
    Ok(())
}

/// The folder in which `mod <name>;` declared in `file` looks for its
/// source: beside a crate root or `mod.rs`, below a folder named after any
/// other file.
fn module_dir(file: &Path) -> PathBuf {
    let parent = file.parent().unwrap_or(file);
    match file.file_name().and_then(|name| name.to_str()) {
        Some("lib.rs" | "main.rs" | "mod.rs") => parent.to_path_buf(),
        _ => parent.join(file.file_stem().unwrap_or_default()),
    }
}

/// The counted lines of one file and the names of the test modules it
/// declares out of line.
#[derive(Debug, PartialEq, Eq)]
struct FileCount {
    lines: u64,
    test_modules: Vec<String>,
}

fn count_source(source: &str) -> FileCount {
    let lines: Vec<&str> = source.lines().collect();
    let mut count = FileCount {
        lines: 0,
        test_modules: Vec::new(),
    };
    let mut index = 0;
    while let Some(line) = lines.get(index) {
        if line.trim() == "#[cfg(test)]"
            && let Some(module) = test_module(&lines, index)
        {
            count.test_modules.extend(module.out_of_line);
            index = module.end + 1;
            continue;
        }
        let code = line.trim();
        if !code.is_empty() && !code.starts_with("//") {
            count.lines += 1;
        }
        index += 1;
    }
    count
}

/// A `#[cfg(test)]` module found in a file's lines.
struct TestModule {
    /// The index of its last line: the closing brace, or the declaration
    /// itself when the module is empty or out of line.
    end: usize,
    /// Its name when its body lives in another file.
    out_of_line: Option<String>,
}

/// Finds the module that the `#[cfg(test)]` at `start` applies to, or
/// `None` when the attribute applies to another item.
///
/// The workspace is held to rustfmt, so further attributes sit between the
/// cfg and the item at the same indent or deeper, and the module's closing
/// brace is the first later line that is a lone `}` at the cfg's indent.
/// That spares a parser for braces inside literals and comments.
fn test_module(lines: &[&str], start: usize) -> Option<TestModule> {
    let indent = indent_of(lines.get(start)?);
    let (offset, item) = lines.iter().enumerate().skip(start + 1).find(|(_, line)| {
        let code = line.trim_start();
        !(code.is_empty()
            || indent_of(line) > indent
            || ["#", ")", "]", "//"]
                .iter()
                .any(|prefix| code.starts_with(prefix)))
    })?;
    let item = item.trim();
    let item = match item.strip_prefix("pub") {
        Some(rest) if rest.starts_with('(') => rest.split_once(") ")?.1,
        Some(rest) => rest.strip_prefix(' ')?,
        None => item,
    };
    let rest = item.strip_prefix("mod ")?;
    let name_end = rest
        .find(|character: char| !(character.is_alphanumeric() || character == '_'))
        .unwrap_or(rest.len());
    let (name, tail) = rest.split_at(name_end);
    match tail {
        ";" => Some(TestModule {
            end: offset,
            out_of_line: Some(name.to_owned()),
        }),
        " {}" => Some(TestModule {
            end: offset,
            out_of_line: None,
        }),
        " {" => {
            let end = lines
                .iter()
                .enumerate()
                .skip(offset + 1)
                .find(|(_, line)| indent_of(line) == indent && line.trim() == "}")?;
            Some(TestModule {
                end: end.0,
                out_of_line: None,
            })
        }
        _ => None,
    }
}

fn indent_of(line: &str) -> usize {
    line.len() - line.trim_start().len()
}

#[cfg(test)]
mod tests {
    use super::{FileCount, count_source as counted, share};

    #[test]
    fn size_report_json_share_rounds_to_three_decimals() {
        for (total, expected) in [
            (0, 0.0),
            (59, 0.0),
            (60, 0.001),
            (12_345, 0.104),
            (119_000, 1.0),
            (238_000, 2.0),
        ] {
            assert!(
                (share(total) - expected).abs() < 1e-9,
                "share({total}) = {} is {expected}",
                share(total)
            );
        }
    }

    #[test]
    fn size_report_counts_an_empty_file_as_zero() {
        assert_eq!(
            counted(""),
            FileCount {
                lines: 0,
                test_modules: Vec::new()
            }
        );
    }

    #[test]
    fn size_report_counts_a_single_code_line_without_a_newline() {
        assert_eq!(counted("fn main() {}").lines, 1);
    }

    #[test]
    fn size_report_counts_a_cfg_test_item_that_is_not_a_module() {
        assert_eq!(counted("#[cfg(test)]\nuse std::fs;\n").lines, 2);
    }

    #[test]
    fn size_report_counts_a_trailing_cfg_test_with_no_item() {
        assert_eq!(counted("fn a() {}\n#[cfg(test)]\n").lines, 2);
    }

    #[test]
    fn size_report_counts_names_each_out_of_line_test_module() {
        assert_eq!(
            counted("mod a;\n#[cfg(test)]\nmod tests;\n#[cfg(test)]\npub(crate) mod more;\n"),
            FileCount {
                lines: 1,
                test_modules: vec!["tests".to_owned(), "more".to_owned()]
            }
        );
    }

    #[test]
    fn size_report_counts_stops_a_test_module_at_its_own_closing_brace() {
        let source = "mod outer {\n    #[cfg(test)]\n    mod tests {\n        fn f() {\n        }\n    }\n    const A: u8 = 1;\n}\n";
        assert_eq!(counted(source).lines, 3);
    }
}
