//! Tests of `cargo xtask ledger check`, run through the built binary so the
//! exit status and the named findings are the contract under test.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result};
use serde_json::{Value, json};
use tempfile::TempDir;

const MISSING_TEST: &str = "ledger_check_stage_fails_naming_the_row_whose_test_is_missing";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ledger")
        .join(name)
}

fn row(source: &str, disposition: &str, proof: &str, stage: &str) -> String {
    json!({
        "source": source,
        "summary": "An old defect.",
        "cause_class": "design",
        "disposition": disposition,
        "proof": proof,
        "stage": stage,
    })
    .to_string()
}

/// Writes `lines` as a ledger file in a fresh temporary folder.
fn ledger(lines: &[String]) -> Result<(TempDir, PathBuf)> {
    let dir = tempfile::tempdir().context("create the temporary folder")?;
    let path = dir.path().join("ledger.jsonl");
    let mut text = lines.join("\n");
    text.push('\n');
    fs::write(&path, text).context("write the ledger")?;
    Ok((dir, path))
}

fn check(stage: &str, ledger: &Path, list: &Path) -> Result<Output> {
    xtask(&[
        "ledger",
        "check",
        "--stage",
        stage,
        "--ledger",
        &ledger.display().to_string(),
        "--nextest-list",
        &list.display().to_string(),
    ])
}

fn xtask(args: &[&str]) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .args(args)
        .output()
        .context("start the xtask binary")
}

fn stderr_lines(output: &Output) -> Result<Vec<String>> {
    Ok(String::from_utf8(output.stderr.clone())?
        .lines()
        .map(str::to_owned)
        .collect())
}

/// Asserts the check exited 1 with exactly one finding per entry of
/// `expected`, each finding starting with `ledger: ` and its entry.
fn assert_findings(output: &Output, expected: &[&str]) -> Result<()> {
    assert_eq!(output.status.code(), Some(1), "exit status");
    let lines = stderr_lines(output)?;
    assert_eq!(lines.len(), expected.len(), "findings: {lines:#?}");
    for (line, prefix) in lines.iter().zip(expected) {
        assert!(
            line.starts_with(&format!("ledger: {prefix}")),
            "{line:?} starts with {prefix:?}"
        );
    }
    Ok(())
}

#[test]
fn ledger_check_stage_passes_when_every_row_of_the_stage_is_proved() -> Result<()> {
    let output = check(
        "S1a",
        &fixture("proved.jsonl"),
        &fixture("nextest-list.json"),
    )?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "ledger: stage S1a: 4 rows proved\n"
    );
    assert!(output.stderr.is_empty());
    Ok(())
}

#[test]
fn ledger_check_stage_fails_naming_the_row_whose_test_is_missing() -> Result<()> {
    let mut list: Value = serde_json::from_str(&fs::read_to_string(fixture("nextest-list.json"))?)?;
    let removed = list["rust-suites"]["xtask::ledger"]["testcases"]
        .as_object_mut()
        .context("the fixture lists the ledger tests")?
        .remove(MISSING_TEST);
    assert!(removed.is_some(), "the fixture lists {MISSING_TEST}");
    let dir = tempfile::tempdir()?;
    let pruned = dir.path().join("list.json");
    fs::write(&pruned, list.to_string())?;

    let output = check("S1a", &fixture("proved.jsonl"), &pruned)?;
    assert_findings(
        &output,
        &[&format!(
            "changelog:0.7.0.dev3:555 (line 1): nextest list shows no test {MISSING_TEST} in binary xtask::ledger"
        )],
    )?;
    assert!(output.stdout.is_empty());
    Ok(())
}

#[test]
fn ledger_check_stage_passes_a_later_stage_row_that_names_a_spec_section() -> Result<()> {
    // The S3 row of the fixture is covered_by_test with a spec section as
    // proof: the S1a check passes over it, the S3 check names it.
    let list = fixture("nextest-list.json");
    assert_eq!(
        check("S1a", &fixture("proved.jsonl"), &list)?.status.code(),
        Some(0)
    );
    let output = check("S3", &fixture("proved.jsonl"), &list)?;
    assert_findings(
        &output,
        &["changelog:0.7.1:200 (line 5): proof \"spec 16 reflect pricing"],
    )
}

#[test]
fn ledger_check_stage_passes_other_dispositions_with_any_non_empty_proof() -> Result<()> {
    let (_dir, path) = ledger(&[
        row("rc2:F1.1", "impossible_by_construction", "x", "S2"),
        row("rc2:F1.2", "accepted_gap", "spec 05", "S2"),
        row("rc2:F1.3", "feature_dropped", "ruling", "S2"),
    ])?;
    let output = check("S2", &path, &fixture("nextest-list.json"))?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "ledger: stage S2: 3 rows proved\n"
    );
    Ok(())
}

#[test]
fn ledger_check_stage_passes_an_empty_ledger() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("ledger.jsonl");
    fs::write(&path, "")?;
    let output = check("S5", &path, &fixture("nextest-list.json"))?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "ledger: stage S5: 0 rows proved\n"
    );
    Ok(())
}

#[test]
fn ledger_check_stage_names_every_real_s1a_row_still_proved_by_a_spec_section() -> Result<()> {
    let output = check(
        "S1a",
        &fixture("s1a-rows.jsonl"),
        &fixture("nextest-list.json"),
    )?;
    assert_eq!(output.status.code(), Some(1));
    let mut named: Vec<String> = stderr_lines(&output)?
        .iter()
        .map(|line| {
            assert!(line.contains("is not <repo-relative .rs path>::<test name>"));
            line.trim_start_matches("ledger: ")
                .split_once(' ')
                .map(|(source, _)| source.to_owned())
                .context("a finding starts with its source")
        })
        .collect::<Result<_>>()?;
    named.sort();
    let mut covered: Vec<String> = fs::read_to_string(fixture("s1a-rows.jsonl"))?
        .lines()
        .map(serde_json::from_str::<Value>)
        .filter_map(|row| match row {
            Ok(row) if row["disposition"] == "covered_by_test" => {
                row["source"].as_str().map(|source| Ok(source.to_owned()))
            }
            Ok(_) => None,
            Err(error) => Some(Err(error)),
        })
        .collect::<Result<_, _>>()?;
    covered.sort();
    assert_eq!(covered.len(), 12);
    assert_eq!(named, covered);
    Ok(())
}

#[test]
fn ledger_check_stage_reports_an_unreadable_input_as_usage() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let absent = dir.path().join("absent.jsonl");
    let output = check("S1a", &absent, &fixture("nextest-list.json"))?;
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8(output.stderr)?.starts_with("ledger: cannot read ledger "));

    let not_a_list = dir.path().join("list.json");
    fs::write(&not_a_list, "{\"rust-suites\": []}")?;
    let output = check("S1a", &fixture("proved.jsonl"), &not_a_list)?;
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8(output.stderr)?.contains("is not a nextest JSON list"));
    Ok(())
}

#[test]
fn ledger_row_identity_refuses_duplicate_sources_naming_both_lines() -> Result<()> {
    let (_dir, path) = ledger(&[
        row(
            "memory:release-pipeline-notes#1",
            "accepted_gap",
            "spec 18",
            "S1b",
        ),
        row("rc2:F2.1", "accepted_gap", "spec 18", "S2"),
        row(
            "memory:release-pipeline-notes#1",
            "accepted_gap",
            "spec 18",
            "S3",
        ),
        row(
            "memory:release-pipeline-notes",
            "accepted_gap",
            "spec 18",
            "S3",
        ),
    ])?;
    assert_findings(
        &check("S1b", &path, &fixture("nextest-list.json"))?,
        &["duplicate source memory:release-pipeline-notes#1 on lines 1 and 3"],
    )
}

#[test]
fn ledger_row_identity_refuses_an_empty_proof() -> Result<()> {
    let (_dir, path) = ledger(&[
        row("rc2:F4.1", "impossible_by_construction", "", "S1b"),
        row("rc2:F4.2", "covered_by_test", "", "S1b"),
        row("rc2:F4.3", "covered_by_test", "", "S2"),
    ])?;
    assert_findings(
        &check("S1b", &path, &fixture("nextest-list.json"))?,
        &[
            "rc2:F4.1 (line 1): empty proof",
            "rc2:F4.2 (line 2): empty proof",
        ],
    )
}

#[test]
fn ledger_row_identity_refuses_malformed_test_path_proofs() -> Result<()> {
    let proofs = [
        "spec 02 store: torn tail repair",
        "crates/xtask/tests/ledger.rs",
        "crates/xtask/tests/ledger.rs::",
        "crates/xtask/tests/ledger.rs::two words",
        "/crates/xtask/tests/ledger.rs::t",
        "./crates/xtask/tests/ledger.rs::t",
        "crates/xtask/../xtask/src/ledger.rs::t",
        "crates/xtask/tests/common/mod.rs::t",
        "crates/xtask/tests/common/mod.rs::mod::t",
        "crates/eawf-cli/tests/e2e/main.rs::main::t",
        "crates/eawf-cli/tests/e2e/routing/inner.rs::routing::t",
        "crates/eawf-cli/tests/e2e/routing.rs::routing",
        "crates/eawf-cli/tests/e2e/routing.rs::routingx::t",
        "crates/xtask/benches/ledger.rs::t",
        "crates/xtask/Cargo.toml::t",
        "docs/ledger.rs::t",
    ];
    let lines: Vec<String> = proofs
        .iter()
        .enumerate()
        .map(|(index, proof)| {
            row(
                &format!("changelog:0.1.0:{}", index + 1),
                "covered_by_test",
                proof,
                "S1a",
            )
        })
        .collect();
    let (_dir, path) = ledger(&lines)?;
    let expected: Vec<String> = proofs
        .iter()
        .enumerate()
        .map(|(index, proof)| {
            format!(
                "changelog:0.1.0:{n} (line {n}): proof {proof:?} is not <repo-relative .rs path>::<test name>",
                n = index + 1
            )
        })
        .collect();
    let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_findings(
        &check("S1a", &path, &fixture("nextest-list.json"))?,
        &expected,
    )
}

#[test]
fn ledger_row_identity_refuses_a_test_proof_whose_file_does_not_exist() -> Result<()> {
    let (_dir, path) = ledger(&[row(
        "rc2:E2E.1",
        "covered_by_test",
        "crates/xtask/tests/absent.rs::some_test",
        "S1a",
    )])?;
    assert_findings(
        &check("S1a", &path, &fixture("nextest-list.json"))?,
        &["rc2:E2E.1 (line 1): test file crates/xtask/tests/absent.rs does not exist"],
    )
}

#[test]
fn ledger_row_identity_matches_the_binary_id_of_the_test_location() -> Result<()> {
    let (_dir, path) = ledger(&[
        // A src test is listed by its module path in the crate's binary.
        row(
            "rc2:F2.1",
            "covered_by_test",
            "crates/xtask/src/ledger.rs::source_forms_are_closed",
            "S1a",
        ),
        row(
            "rc2:F2.2",
            "covered_by_test",
            "crates/xtask/src/ledger.rs::tests::source_forms_are_closed",
            "S1a",
        ),
        // The suffix must start at a module boundary.
        row(
            "rc2:F2.3",
            "covered_by_test",
            "crates/xtask/src/ledger.rs::forms_are_closed",
            "S1a",
        ),
        // A tests/ file is its own binary and names the test exactly.
        row(
            "rc2:F2.4",
            "covered_by_test",
            &format!("crates/xtask/tests/ledger.rs::{MISSING_TEST}"),
            "S1a",
        ),
        row(
            "rc2:F2.5",
            "covered_by_test",
            &format!("crates/xtask/tests/workspace.rs::{MISSING_TEST}"),
            "S1a",
        ),
        row(
            "rc2:F2.6",
            "covered_by_test",
            "crates/xtask/tests/ledger.rs::naming_the_row_whose_test_is_missing",
            "S1a",
        ),
        // A src proof does not reach a test binary's tests.
        row(
            "rc2:F2.7",
            "covered_by_test",
            &format!("crates/xtask/src/lib.rs::{MISSING_TEST}"),
            "S1a",
        ),
    ])?;
    assert_findings(
        &check("S1a", &path, &fixture("nextest-list.json"))?,
        &[
            "rc2:F2.3 (line 3): nextest list shows no test forms_are_closed in binary xtask",
            &format!(
                "rc2:F2.5 (line 5): nextest list shows no test {MISSING_TEST} in binary xtask::workspace"
            ),
            "rc2:F2.6 (line 6): nextest list shows no test naming_the_row_whose_test_is_missing in binary xtask::ledger",
            &format!(
                "rc2:F2.7 (line 7): nextest list shows no test {MISSING_TEST} in binary xtask"
            ),
        ],
    )
}

/// Writes a nextest list holding `suites`, each a binary id with the
/// names of its tests.
fn nextest_list(suites: &[(&str, &[&str])]) -> Result<(TempDir, PathBuf)> {
    let suites: serde_json::Map<String, Value> = suites
        .iter()
        .map(|(binary, tests)| {
            let cases: serde_json::Map<String, Value> = tests
                .iter()
                .map(|test| ((*test).to_owned(), json!({"kind": "test"})))
                .collect();
            ((*binary).to_owned(), json!({"testcases": cases}))
        })
        .collect();
    let dir = tempfile::tempdir().context("create the temporary folder")?;
    let path = dir.path().join("list.json");
    fs::write(&path, json!({"rust-suites": suites}).to_string()).context("write the list")?;
    Ok((dir, path))
}

const ROUTING_TEST: &str = "routing::routing_rules_w_selects_the_checkouts_owner_not_the_cwds";

#[test]
fn ledger_row_identity_finds_a_nested_end_to_end_test_in_its_target_binary() -> Result<()> {
    let (_list_dir, list) = nextest_list(&[(
        "eawf-cli::e2e",
        &[ROUTING_TEST, "doctor::doctor_reports_a_check"],
    )])?;
    let (_dir, path) = ledger(&[
        row(
            "rc2:E2E.1",
            "covered_by_test",
            &format!("crates/eawf-cli/tests/e2e/routing.rs::{ROUTING_TEST}"),
            "S1b",
        ),
        // The test must be in the binary, under the file's own module.
        row(
            "rc2:E2E.2",
            "covered_by_test",
            "crates/eawf-cli/tests/e2e/routing.rs::routing::no_such_test",
            "S1b",
        ),
        row(
            "rc2:E2E.3",
            "covered_by_test",
            "crates/eawf-cli/tests/e2e/routing.rs::doctor::doctor_reports_a_check",
            "S1b",
        ),
        row(
            "rc2:E2E.4",
            "covered_by_test",
            "crates/eawf-cli/tests/e2e/absent.rs::absent::some_test",
            "S1b",
        ),
    ])?;
    assert_findings(
        &check("S1b", &path, &list)?,
        &[
            "rc2:E2E.3 (line 3): proof \"crates/eawf-cli/tests/e2e/routing.rs::doctor::doctor_reports_a_check\" is not <repo-relative .rs path>::<test name>",
            "rc2:E2E.4 (line 4): test file crates/eawf-cli/tests/e2e/absent.rs does not exist",
            // The list is read once every row's form and file are checked.
            "rc2:E2E.2 (line 2): nextest list shows no test routing::no_such_test in binary eawf-cli::e2e",
        ],
    )
}

const BIN_TEST: &str =
    "verbs::hub::tests::hub_verbs_restart_on_macos_loads_the_agent_only_after_launchd_unloads_it";

#[test]
fn ledger_row_identity_finds_a_unit_test_of_a_binary_target_in_that_binary() -> Result<()> {
    let (_list_dir, list) = nextest_list(&[
        ("eawf-cli", &["client::tests::connect_refuses_a_stranger"]),
        (
            "eawf-cli::bin/eawf",
            &[BIN_TEST, "cli::tests::walk_stops_at_a_word"],
        ),
    ])?;
    let (_dir, path) = ledger(&[
        // A module `src/main.rs` declares is in the binary target.
        row(
            "changelog:0.6.4:721",
            "covered_by_test",
            &format!("crates/eawf-cli/src/verbs/hub.rs::{BIN_TEST}"),
            "S1b",
        ),
        row(
            "changelog:0.6.4:722",
            "covered_by_test",
            "crates/eawf-cli/src/main.rs::cli::tests::walk_stops_at_a_word",
            "S1b",
        ),
        // A module of the library is looked up in the library only.
        row(
            "changelog:0.6.4:723",
            "covered_by_test",
            &format!("crates/eawf-cli/src/client.rs::{BIN_TEST}"),
            "S1b",
        ),
        row(
            "changelog:0.6.4:724",
            "covered_by_test",
            "crates/eawf-cli/src/client.rs::tests::connect_refuses_a_stranger",
            "S1b",
        ),
        row(
            "changelog:0.6.4:725",
            "covered_by_test",
            "crates/eawf-cli/src/verbs/hub.rs::tests::no_such_test",
            "S1b",
        ),
    ])?;
    assert_findings(
        &check("S1b", &path, &list)?,
        &[
            &format!(
                "changelog:0.6.4:723 (line 3): nextest list shows no test {BIN_TEST} in binary eawf-cli"
            ),
            "changelog:0.6.4:725 (line 5): nextest list shows no test tests::no_such_test in binary eawf-cli::bin/eawf",
        ],
    )
}

const PIPE_TEST: &str = "windows_pipe::pipe_bind_and_ping";
const PIPE_E2E_TEST: &str = "pipe_windows::pipe_status_reaches_the_running_hub_over_the_pipe";

#[test]
fn ledger_row_identity_takes_a_windows_only_test_by_its_source_off_windows() -> Result<()> {
    // The list of a host that is not Windows: neither test is built.
    let (_list_dir, list) = nextest_list(&[
        ("eawf-hub::transport", &[]),
        ("eawf-cli::e2e", &[ROUTING_TEST]),
    ])?;
    let windows_only = [
        format!("crates/eawf-hub/tests/transport.rs::{PIPE_TEST}"),
        format!("crates/eawf-cli/tests/e2e/pipe_windows.rs::{PIPE_E2E_TEST}"),
    ];
    let (_dir, path) = ledger(&[
        row(
            "changelog:0.6.0:795",
            "covered_by_test",
            &windows_only[0],
            "S1b",
        ),
        row(
            "changelog:0.6.0:796",
            "covered_by_test",
            &windows_only[1],
            "S1b",
        ),
    ])?;
    let output = check("S1b", &path, &list)?;
    if cfg!(windows) {
        // On Windows the list is the only proof.
        assert_findings(
            &output,
            &[
                &format!(
                    "changelog:0.6.0:795 (line 1): nextest list shows no test {PIPE_TEST} in binary eawf-hub::transport"
                ),
                &format!(
                    "changelog:0.6.0:796 (line 2): nextest list shows no test {PIPE_E2E_TEST} in binary eawf-cli::e2e"
                ),
            ],
        )?;
    } else {
        assert_eq!(output.status.code(), Some(0), "{output:?}");
        assert_eq!(
            String::from_utf8(output.stdout)?,
            format!(
                "ledger: changelog:0.6.0:795 (line 1): {PIPE_TEST} is cfg(windows); found in crates/eawf-hub/tests/transport.rs, unverified on this host\n\
                 ledger: changelog:0.6.0:796 (line 2): {PIPE_E2E_TEST} is cfg(windows); found in crates/eawf-cli/tests/e2e/pipe_windows.rs, unverified on this host\n\
                 ledger: stage S1b: 2 rows proved, 2 unverified on this host\n"
            )
        );
        assert!(output.stderr.is_empty());
    }

    // A test outside a cfg(windows) item, a name no function has and a
    // function that is no test still need the list.
    let (_dir, path) = ledger(&[
        row(
            "changelog:0.6.0:797",
            "covered_by_test",
            "crates/eawf-hub/tests/transport.rs::transport_conformance_over_the_host_endpoint",
            "S1b",
        ),
        row(
            "changelog:0.6.0:798",
            "covered_by_test",
            "crates/eawf-hub/tests/transport.rs::windows_pipe::pipe_no_such_test",
            "S1b",
        ),
        row(
            "changelog:0.6.0:799",
            "covered_by_test",
            "crates/eawf-cli/tests/e2e/pipe_windows.rs::pipe_windows::pipe_exists",
            "S1b",
        ),
    ])?;
    assert_findings(
        &check("S1b", &path, &list)?,
        &[
            "changelog:0.6.0:797 (line 1): nextest list shows no test transport_conformance_over_the_host_endpoint in binary eawf-hub::transport",
            "changelog:0.6.0:798 (line 2): nextest list shows no test windows_pipe::pipe_no_such_test in binary eawf-hub::transport",
            "changelog:0.6.0:799 (line 3): nextest list shows no test pipe_windows::pipe_exists in binary eawf-cli::e2e",
        ],
    )
}

#[test]
fn ledger_row_identity_refuses_a_source_of_another_form() -> Result<()> {
    let sources = [
        "changelog:0.7.1",
        "changelog::12",
        "changelog:0.7.1:012",
        "changelog:0.7.1:x",
        "rc2:",
        "rc2:F1 1",
        "memory:",
        "memory:note#",
        "memory:note#0",
        "memory:note#1#2",
        "issue:12",
        "",
    ];
    let lines: Vec<String> = sources
        .iter()
        .map(|source| row(source, "accepted_gap", "spec 05", "S2"))
        .collect();
    let (_dir, path) = ledger(&lines)?;
    let expected: Vec<String> = sources
        .iter()
        .enumerate()
        .map(|(index, source)| format!("line {}: source {source:?} is not ", index + 1))
        .collect();
    let expected: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_findings(
        &check("S2", &path, &fixture("nextest-list.json"))?,
        &expected,
    )
}

#[test]
fn ledger_schema_refuses_unknown_fields_and_values_with_their_line() -> Result<()> {
    let mut extra: Value = serde_json::from_str(&row("rc2:F5.1", "accepted_gap", "p", "S2"))?;
    extra["owner"] = json!("someone");
    let mut missing: Value = serde_json::from_str(&row("rc2:F5.2", "accepted_gap", "p", "S2"))?;
    missing
        .as_object_mut()
        .context("a row is an object")?
        .remove("cause_class");
    let mut cause: Value = serde_json::from_str(&row("rc2:F5.3", "accepted_gap", "p", "S2"))?;
    cause["cause_class"] = json!("luck");
    let (_dir, path) = ledger(&[
        row("rc2:F5.0", "accepted_gap", "p", "S2"),
        extra.to_string(),
        missing.to_string(),
        cause.to_string(),
        row("rc2:F5.4", "fixed", "p", "S2"),
        row("rc2:F5.5", "accepted_gap", "p", "S4"),
        row("rc2:F5.6", "accepted_gap", "p", "s2"),
        "not json".to_owned(),
        String::new(),
        r#"["rc2:F5.7", "s", "design", "accepted_gap", "p", "S2"]"#.to_owned(),
    ])?;
    let output = check("S2", &path, &fixture("nextest-list.json"))?;
    assert_findings(
        &output,
        &[
            "line 2: unknown field `owner`",
            "line 3: missing field `cause_class`",
            "line 4: unknown variant `luck`",
            "line 5: unknown variant `fixed`",
            "line 6: unknown variant `S4`",
            "line 7: unknown variant `s2`",
            "line 8: a row is one JSON object",
            "line 9: a row is one JSON object",
            "line 10: a row is one JSON object",
        ],
    )
}

#[test]
fn ledger_schema_holds_the_summary_to_200_characters() -> Result<()> {
    let summary = |chars: usize| -> Result<String> {
        let mut value: Value =
            serde_json::from_str(&row(&format!("rc2:S{chars}"), "accepted_gap", "p", "S2"))?;
        // A two-byte character shows the limit counts characters, not bytes.
        value["summary"] = json!("é".repeat(chars));
        Ok(value.to_string())
    };
    let (_dir, path) = ledger(&[summary(0)?, summary(200)?, summary(201)?])?;
    assert_findings(
        &check("S2", &path, &fixture("nextest-list.json"))?,
        &["line 3: summary of rc2:S201 has 201 characters, more than 200"],
    )
}

#[test]
fn ledger_schema_rejects_an_unknown_stage_as_usage() -> Result<()> {
    let list = fixture("nextest-list.json");
    assert_eq!(
        check("S1a", &fixture("proved.jsonl"), &list)?.status.code(),
        Some(0),
        "a known stage is accepted"
    );
    for stage in ["S4", "dropped", "s1a", ""] {
        let output = check(stage, &fixture("proved.jsonl"), &list)?;
        assert_eq!(output.status.code(), Some(2), "--stage {stage:?}");
        assert!(output.stdout.is_empty());
    }
    assert_eq!(xtask(&["ledger", "check"])?.status.code(), Some(2));
    assert_eq!(xtask(&["ledger"])?.status.code(), Some(2));
    Ok(())
}

#[test]
fn ledger_schema_parses_the_27_real_s1a_rows_with_unique_sources() -> Result<()> {
    let text = fs::read_to_string(fixture("s1a-rows.jsonl"))?;
    let mut sources: Vec<String> = text
        .lines()
        .map(|line| -> Result<String> {
            let row: Value = serde_json::from_str(line)?;
            assert_eq!(row["stage"], "S1a");
            row["source"]
                .as_str()
                .map(str::to_owned)
                .context("a row has a source")
        })
        .collect::<Result<_>>()?;
    assert_eq!(sources.len(), 27);
    sources.sort();
    sources.dedup();
    assert_eq!(sources.len(), 27);

    // No S1b row: every line passes the schema and the source identity, so
    // the check has nothing left to find.
    let output = check(
        "S1b",
        &fixture("s1a-rows.jsonl"),
        &fixture("nextest-list.json"),
    )?;
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    assert_eq!(
        String::from_utf8(output.stdout)?,
        "ledger: stage S1b: 0 rows proved\n"
    );
    Ok(())
}
