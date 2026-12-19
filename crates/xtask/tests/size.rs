//! `cargo xtask size` on a fixture workspace: each test copies the fixture
//! into a temporary folder and runs the built binary there, so the counts,
//! the printed shapes and the exit status are the contract under test.
//!
//! The fixture's hand counts, noted in each of its source files: alpha 12,
//! beta 11, zz-last 0.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tempfile::TempDir;

const REFERENCE: u64 = 119_000;

/// Copies the fixture workspace into a fresh temporary folder.
fn fixture() -> Result<TempDir> {
    let dir = tempfile::tempdir().context("create the temporary folder")?;
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/size");
    copy_tree(&source, dir.path())?;
    Ok(dir)
}

fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from).with_context(|| format!("read {}", from.display()))? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_tree(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

fn size(dir: &Path, args: &[&str]) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("size")
        .args(args)
        .current_dir(dir)
        .output()
        .context("start the xtask binary")
}

fn json_report(dir: &Path) -> Result<Value> {
    let output = size(dir, &["--json"])?;
    assert_eq!(output.status.code(), Some(0), "exit status");
    serde_json::from_slice(&output.stdout).context("parse the --json output")
}

#[test]
fn size_report_counts_the_hand_counted_lines_of_each_crate() -> Result<()> {
    let dir = fixture()?;
    let report = json_report(dir.path())?;
    assert_eq!(
        report["crates"],
        json!([
            {"crate": "alpha", "lines": 12},
            {"crate": "beta", "lines": 11},
            {"crate": "zz-last", "lines": 0},
        ])
    );
    assert_eq!(report["total"], json!(23));
    Ok(())
}

#[test]
fn size_report_counts_nothing_from_tests_benches_or_examples() -> Result<()> {
    let dir = fixture()?;
    let before = json_report(dir.path())?;
    // A test module's own file, and the folders outside src/, never count.
    let code = "pub fn more() -> u32 {\n    1\n}\n";
    for path in ["tests", "benches", "examples", "src/tests"] {
        let folder = dir.path().join("crates/beta").join(path);
        fs::create_dir_all(&folder)?;
        fs::write(folder.join("more.rs"), code)?;
    }
    fs::write(dir.path().join("crates/beta/src/tests.rs"), code)?;
    assert_eq!(json_report(dir.path())?, before);
    Ok(())
}

#[test]
fn size_report_counts_a_new_source_line_under_src() -> Result<()> {
    let dir = fixture()?;
    let path = dir.path().join("crates/beta/src/bin/tool.rs");
    let source = fs::read_to_string(&path)?;
    fs::write(&path, format!("{source}\nconst ADDED: u8 = 1;\n"))?;
    let report = json_report(dir.path())?;
    assert_eq!(report["crates"][1], json!({"crate": "beta", "lines": 12}));
    assert_eq!(report["total"], json!(24));
    Ok(())
}

#[test]
fn size_report_counts_fails_with_status_2_outside_a_workspace() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let output = size(dir.path(), &[])?;
    assert_eq!(output.status.code(), Some(2), "exit status");
    assert!(output.stdout.is_empty(), "nothing on standard output");
    assert!(String::from_utf8(output.stderr)?.starts_with("size: "));
    Ok(())
}

#[test]
fn size_report_json_prints_the_closed_shape_against_the_reference() -> Result<()> {
    let dir = fixture()?;
    let report = json_report(dir.path())?;
    let mut keys: Vec<&str> = report
        .as_object()
        .context("the report is an object")?
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["crates", "reference", "share", "total"]);
    for entry in report["crates"].as_array().context("crates is an array")? {
        let mut keys: Vec<&str> = entry
            .as_object()
            .context("a crate entry is an object")?
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["crate", "lines"]);
    }
    assert_eq!(report["reference"], json!(REFERENCE));
    let share = report["share"].as_f64().context("share is a number")?;
    assert!(share.abs() < 1e-9, "23 / 119000 rounds to 0.000: {share}");
    Ok(())
}

#[test]
fn size_report_json_sorts_the_crates_by_name_not_by_folder() -> Result<()> {
    let dir = fixture()?;
    let report = json_report(dir.path())?;
    let names: Vec<&str> = report["crates"]
        .as_array()
        .context("crates is an array")?
        .iter()
        .filter_map(|entry| entry["crate"].as_str())
        .collect();
    assert_eq!(names, ["alpha", "beta", "zz-last"]);
    Ok(())
}

#[test]
fn size_report_json_text_form_prints_one_line_per_crate_and_the_total() -> Result<()> {
    let dir = fixture()?;
    let output = size(dir.path(), &[])?;
    assert_eq!(output.status.code(), Some(0), "exit status");
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "alpha   12\n\
         beta    11\n\
         zz-last  0\n\
         total   23 of 119000 (0.000)\n"
    );
    Ok(())
}

#[test]
fn size_report_json_refuses_an_unknown_flag_with_status_2() -> Result<()> {
    let dir = fixture()?;
    let output = size(dir.path(), &["--yaml"])?;
    assert_eq!(output.status.code(), Some(2), "exit status");
    assert!(output.stdout.is_empty(), "nothing on standard output");
    Ok(())
}
