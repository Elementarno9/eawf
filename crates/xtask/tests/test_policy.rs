//! The test policy the runner and the source tree enforce: the nextest
//! profiles and slow-test timeout, the quarantine filter, and the rule that
//! only end-to-end and live tests spawn a binary.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Context, Result};
use regex::Regex;
use serde_json::json;
use tempfile::TempDir;

/// The fire proof of the slow-test timeout; the first override of
/// `.config/nextest.toml` names it.
const SLOW_TIMEOUT_TEST: &str = "nextest_slow_timeout_reports_slow_and_terminates_hung_tests";

/// The property tests that take seconds at the nightly case count, in
/// order: the nightly profile gives each a longer limit.
const SLOW_PROPERTIES: [&str; 8] = [
    "record_kinds_roundtrip_blob_ref",
    "record_kinds_roundtrip_criterion_evidence",
    "record_kinds_roundtrip_milestone_sealed",
    "record_kinds_roundtrip_run_status",
    "record_kinds_roundtrip_segment_open",
    "record_kinds_roundtrip_task_status",
    "seal_no_committed_digest_in_generated_decision_rows",
    "seal_no_committed_digest_in_generated_seals",
];

/// The property tests that take about 0.1 s at the nightly case count.
const QUICK_PROPERTIES: [&str; 7] = [
    "transition_batch_table_refuses_every_other_pair",
    "transition_other_tables_refuse_every_other_milestone_pair",
    "transition_other_tables_refuse_every_other_plan_revision_pair",
    "transition_other_tables_refuse_every_other_question_pair",
    "transition_other_tables_refuse_every_other_track_pair",
    "transition_run_table_refuses_every_other_pair",
    "transition_task_table_refuses_every_other_pair",
];

fn workspace_root() -> Result<&'static Path> {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .context("the xtask crate sits two levels below the workspace root")
}

/// The value at the dotted `path` of `table`.
fn lookup<'a>(table: &'a toml::Table, path: &str) -> Result<&'a toml::Value> {
    let mut keys = path.split('.');
    let first = keys.next().context("a non-empty path")?;
    let mut value = table.get(first).with_context(|| format!("{path} is set"))?;
    for key in keys {
        value = value.get(key).with_context(|| format!("{path} is set"))?;
    }
    Ok(value)
}

/// Copies the folder `from` into `to`, recursively.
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

#[test]
fn nextest_profiles_pin_retries_timeouts_junit_and_the_serial_group() -> Result<()> {
    let path = workspace_root()?.join(".config/nextest.toml");
    let config: toml::Table = toml::from_str(&fs::read_to_string(&path)?)?;
    let integer = |key: &str| -> Result<i64> {
        lookup(&config, key)?
            .as_integer()
            .with_context(|| format!("{key} is an integer"))
    };
    let string = |key: &str| -> Result<&str> {
        lookup(&config, key)?
            .as_str()
            .with_context(|| format!("{key} is a string"))
    };

    assert_eq!(integer("profile.default.retries")?, 0);
    assert_eq!(
        lookup(&config, "profile.default.fail-fast")?.as_bool(),
        Some(false)
    );
    assert_eq!(string("profile.default.slow-timeout.period")?, "5s");
    assert_eq!(integer("profile.default.slow-timeout.terminate-after")?, 4);
    // A stalled hosted runner gets 120 s before a test is terminated.
    for profile in ["ci", "nightly"] {
        assert_eq!(
            string(&format!("profile.{profile}.slow-timeout.period"))?,
            "5s"
        );
        assert_eq!(
            integer(&format!("profile.{profile}.slow-timeout.terminate-after"))?,
            24
        );
    }

    assert_eq!(integer("profile.ci.retries")?, 0);
    assert_eq!(integer("profile.nightly.retries")?, 2);
    // JUnit paths are relative to `<store.dir>/<profile>`, and the store
    // stays at its default `target/nextest`.
    assert!(!config.contains_key("store"), "the store keeps its default");
    assert_eq!(string("profile.ci.junit.path")?, "junit.xml");
    assert_eq!(string("profile.nightly.junit.path")?, "junit.xml");
    assert!(lookup(&config, "profile.default.junit").is_err());

    assert_eq!(string("profile.live.default-filter")?, "test(/^live_/)");
    assert_eq!(integer("test-groups.serial.max-threads")?, 1);

    let mut overrides = Vec::new();
    for (name, profile) in lookup(&config, "profile")?
        .as_table()
        .context("profile is a table")?
    {
        for entry in profile
            .get("overrides")
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
        {
            overrides.push((name.as_str(), entry));
        }
    }
    let profiles: Vec<&str> = overrides.iter().map(|(profile, _)| *profile).collect();
    assert_eq!(
        profiles,
        [
            "default", "default", "default", "default", "default", "default", "nightly"
        ]
    );
    let slow = overrides[0]
        .1
        .as_table()
        .context("an override is a table")?;
    assert_eq!(
        slow.keys().map(String::as_str).collect::<Vec<_>>(),
        ["filter", "slow-timeout"]
    );
    assert_eq!(
        slow.get("filter").and_then(toml::Value::as_str),
        Some(format!("test(={SLOW_TIMEOUT_TEST})").as_str())
    );
    // The log replay property alone gets a longer timeout, on Windows only.
    let replay = overrides[1]
        .1
        .as_table()
        .context("an override is a table")?;
    assert_eq!(
        replay.keys().map(String::as_str).collect::<Vec<_>>(),
        ["filter", "platform", "slow-timeout"]
    );
    assert_eq!(
        replay.get("filter").and_then(toml::Value::as_str),
        Some("test(=log_append_replay_prop)")
    );
    assert_eq!(
        replay.get("platform").and_then(toml::Value::as_str),
        Some("cfg(windows)")
    );
    let replay_timeout = replay
        .get("slow-timeout")
        .and_then(toml::Value::as_table)
        .context("the replay override's slow-timeout is a table")?;
    assert_eq!(
        replay_timeout.get("period").and_then(toml::Value::as_str),
        Some("30s")
    );
    assert_eq!(
        replay_timeout
            .get("terminate-after")
            .and_then(toml::Value::as_integer),
        Some(4)
    );
    assert_eq!(replay_timeout.len(), 2, "period and terminate-after only");
    // The seventeen tests slowed by synced store writes, process starts or
    // npm installs get a longer timeout, on Windows only.
    let walk = overrides[2]
        .1
        .as_table()
        .context("an override is a table")?;
    assert_eq!(
        walk.keys().map(String::as_str).collect::<Vec<_>>(),
        ["filter", "platform", "slow-timeout"]
    );
    assert_eq!(
        walk.get("filter").and_then(toml::Value::as_str),
        Some(
            "test(=lifecycle_mutations_apply_every_edge_of_each_entity) \
             | test(=entity_reads_show_and_list_every_group_with_typed_refusals) \
             | test(=preflight_z5_seal_p3_refuses_each_legacy_state_path_naming_the_first_commit) \
             | test(=import_git_convert_stopped_after_step_8_resumes_and_finishes_steps_9_to_11) \
             | test(=affected_selection_selects_every_crate_for_a_build_configuration_change) \
             | test(=shadow_registration_refuses_registering_or_moving_onto_a_shadow_folder) \
             | test(=statusline::statusline_goldens_fit_columns_less_the_settings_padding) \
             | test(=entity_routes_answer_the_ten_routes_with_rows_and_a_cursor) \
             | test(=entity_routes_imported_seals_read_released_or_accepted_whatever_the_tag) \
             | test(=worker_claude_types_equal_those_generated_from_the_committed_schemas) \
             | test(=worker_claude_types_go_stale_when_a_schema_file_changes) \
             | test(=worker_claude_types_pass_tsc_over_the_package) \
             | test(=worker_claude_lockfile_bundle_leaves_the_sdk_external) \
             | test(=worker_claude_hello_relays_a_recorded_session_as_hello_events_and_report) \
             | test(=worker_claude_isolation_passes_no_settings_source_memory_or_sandbox) \
             | test(=worker_claude_judge_sends_guard_judge_and_obeys_the_hub_or_its_timeout) \
             | test(=worker_claude_steer_queues_steering_interrupts_and_calls_no_hub_tool)"
        )
    );
    assert_eq!(
        walk.get("platform").and_then(toml::Value::as_str),
        Some("cfg(windows)")
    );
    let walk_timeout = walk
        .get("slow-timeout")
        .and_then(toml::Value::as_table)
        .context("the walk override's slow-timeout is a table")?;
    assert_eq!(
        walk_timeout.get("period").and_then(toml::Value::as_str),
        Some("30s")
    );
    assert_eq!(
        walk_timeout
            .get("terminate-after")
            .and_then(toml::Value::as_integer),
        Some(4)
    );
    assert_eq!(walk_timeout.len(), 2, "period and terminate-after only");
    // The two timing-bound hook tests run alone, on every platform.
    let alone = overrides[3]
        .1
        .as_table()
        .context("an override is a table")?;
    assert_eq!(
        alone.keys().map(String::as_str).collect::<Vec<_>>(),
        ["filter", "threads-required"]
    );
    assert_eq!(
        alone.get("filter").and_then(toml::Value::as_str),
        Some(
            "binary(e2e) & (test(=contract::cold_hub_hook_events_add_no_unreachable_row) \
             | test(=contract::hook_startup_unmanaged_stand_down_p99_is_within_the_os_budget))"
        )
    );
    assert_eq!(
        alone.get("threads-required").and_then(toml::Value::as_str),
        Some("num-test-threads")
    );
    // The end-to-end binaries, whose first test may build eawfd, get 30 s
    // before slow and 120 s before the kill, on every platform.
    let e2e = overrides[4]
        .1
        .as_table()
        .context("an override is a table")?;
    assert_eq!(
        e2e.keys().map(String::as_str).collect::<Vec<_>>(),
        ["filter", "slow-timeout"]
    );
    assert_eq!(
        e2e.get("filter").and_then(toml::Value::as_str),
        Some("binary(e2e)")
    );
    let e2e_timeout = e2e
        .get("slow-timeout")
        .and_then(toml::Value::as_table)
        .context("the end-to-end override's slow-timeout is a table")?;
    assert_eq!(
        e2e_timeout.get("period").and_then(toml::Value::as_str),
        Some("30s")
    );
    assert_eq!(
        e2e_timeout
            .get("terminate-after")
            .and_then(toml::Value::as_integer),
        Some(4)
    );
    assert_eq!(e2e_timeout.len(), 2, "period and terminate-after only");
    // The hub test modules whose first use builds the fake worker get the
    // same limit.
    let worker = overrides[5]
        .1
        .as_table()
        .context("an override is a table")?;
    assert_eq!(
        worker.keys().map(String::as_str).collect::<Vec<_>>(),
        ["filter", "slow-timeout"]
    );
    let filter = worker
        .get("filter")
        .and_then(toml::Value::as_str)
        .context("the fake worker override has a filter")?;
    let (modules, binaries) = filter
        .strip_prefix("package(eawf-hub) & test(/^(")
        .and_then(|rest| rest.strip_suffix(")_/)"))
        .and_then(|rest| rest.split_once(")::/) | package(eawf-hub) & binary(/^("))
        .context("the filter names modules and prefixes of test binaries of eawf-hub")?;
    let named: Vec<&str> = modules.split('|').collect();
    assert_eq!(named, fake_worker_modules()?);
    let prefixes: Vec<&str> = binaries.split('|').collect();
    for binary in fake_worker_binaries()? {
        let prefix = binary.split_once('_').map(|(prefix, _)| prefix);
        assert!(
            prefix.is_some_and(|prefix| prefixes.contains(&prefix)),
            "{binary} starts the fake worker and has the short limit"
        );
    }
    assert_eq!(
        worker.get("slow-timeout").and_then(toml::Value::as_table),
        Some(e2e_timeout)
    );
    Ok(())
}

/// The nightly run raises the case count of every test in a `proptest!`
/// block, whatever count the block sets. A new one belongs in one of the two
/// lists once it is timed at `PROPTEST_CASES=10000`; one that costs disk
/// syncs drives a `TestRunner` instead, which keeps its own count.
#[test]
fn nextest_nightly_limits_cover_every_property_test_the_case_count_reaches() -> Result<()> {
    let root = workspace_root()?;
    let mut known: Vec<&str> = SLOW_PROPERTIES
        .into_iter()
        .chain(QUICK_PROPERTIES)
        .collect();
    known.sort_unstable();
    assert_eq!(property_tests(&root.join("crates"))?, known);

    let config: toml::Table =
        toml::from_str(&fs::read_to_string(root.join(".config/nextest.toml"))?)?;
    let overrides = lookup(&config, "profile.nightly.overrides")?
        .as_array()
        .context("the nightly overrides are an array")?;
    let filter = SLOW_PROPERTIES
        .map(|name| format!("test(={name})"))
        .join(" | ");
    let expected: toml::Table = toml::from_str(&format!(
        "filter = \"{filter}\"\nslow-timeout = {{ period = \"60s\", terminate-after = 5 }}"
    ))?;
    assert_eq!(overrides, &[toml::Value::Table(expected)]);
    Ok(())
}

/// The names of the tests in the `proptest!` blocks under `folder`, sorted.
fn property_tests(folder: &Path) -> Result<Vec<String>> {
    let block = Regex::new(r"(?m)^\s*proptest!")?;
    let property = Regex::new(r"(?m)^\s*fn (\w+)\(\s*\w+ in ")?;
    let mut folders = vec![folder.to_owned()];
    let mut names = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder)? {
            let path = entry?.path();
            if path.is_dir() {
                folders.push(path);
            } else if path.extension().is_some_and(|extension| extension == "rs") {
                let text = fs::read_to_string(&path)?;
                if block.is_match(&text) {
                    names.extend(property.captures_iter(&text).map(|name| name[1].to_owned()));
                }
            }
        }
    }
    names.sort();
    Ok(names)
}

/// The eawf-hub modules whose tests start the fake worker, in order: each
/// source file that calls `fake_worker` or `scenario`, or uses the
/// scheduler queue's test fixture, which starts it too.
fn fake_worker_modules() -> Result<Vec<String>> {
    let source = workspace_root()?.join("crates/eawf-hub/src");
    let mut folders = vec![source.clone()];
    let mut modules = Vec::new();
    while let Some(folder) = folders.pop() {
        for entry in fs::read_dir(&folder)? {
            let path = entry?.path();
            if path.is_dir() {
                folders.push(path);
                continue;
            }
            let text = fs::read_to_string(&path)?;
            if ["fake_worker()", "scenario(", "queue::testing::"]
                .iter()
                .any(|mark| text.contains(mark))
            {
                let module: Vec<_> = path
                    .strip_prefix(&source)?
                    .with_extension("")
                    .iter()
                    .map(|part| part.to_string_lossy().into_owned())
                    .collect();
                modules.push(module.join("::"));
            }
        }
    }
    modules.sort();
    Ok(modules)
}

/// The test binaries of eawf-hub that start the fake worker: each that names
/// it or uses the shared hub of `common/batch_hub.rs`, which does.
fn fake_worker_binaries() -> Result<Vec<String>> {
    let mut binaries = Vec::new();
    for entry in fs::read_dir(workspace_root()?.join("crates/eawf-hub/tests"))? {
        let path = entry?.path();
        if path.extension().is_none_or(|extension| extension != "rs") {
            continue;
        }
        let text = fs::read_to_string(&path)?;
        if ["\"fake-worker\"", "\"common/batch_hub.rs\""]
            .iter()
            .any(|mark| text.contains(mark))
        {
            let name = path.file_stem().context("a source file has a name")?;
            binaries.push(name.to_string_lossy().into_owned());
        }
    }
    Ok(binaries)
}

#[test]
fn nextest_slow_timeout_reports_slow_and_terminates_hung_tests() -> Result<()> {
    let root = workspace_root()?;
    let fixture = TempDir::new()?;
    let target = TempDir::new()?;
    copy_tree(
        &root.join("crates/xtask/tests/fixtures/nextest"),
        fixture.path(),
    )?;
    // nextest refuses a configuration whose binary() filter matches no
    // binary of the workspace it runs in, so the fixture gets an empty
    // end-to-end binary, as every crate with spawning tests has.
    let e2e = fixture.path().join("tests/e2e");
    fs::create_dir_all(&e2e)?;
    fs::write(e2e.join("main.rs"), "//! No end-to-end test.\n")?;
    // Likewise for a package() filter: an empty member with one of
    // the test binaries named there stands for the hub.
    let hub = fixture.path().join("eawf-hub");
    fs::create_dir_all(hub.join("src"))?;
    fs::write(hub.join("src/lib.rs"), "//! No test.\n")?;
    fs::create_dir_all(hub.join("tests"))?;
    fs::write(hub.join("tests/batch_loop.rs"), "//! No test.\n")?;
    fs::write(
        hub.join("Cargo.toml"),
        "[package]\nname = \"eawf-hub\"\nversion = \"0.0.0\"\nedition = \"2024\"\n",
    )?;
    let manifest = fixture.path().join("Cargo.toml");
    let root_manifest = fs::read_to_string(&manifest)?;
    fs::write(
        &manifest,
        root_manifest.replace("[workspace]", "[workspace]\nmembers = [\"eawf-hub\"]"),
    )?;

    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let mut command = Command::new(cargo);
    command
        .args(["nextest", "run", "--profile", "default", "--color", "never"])
        .arg("--config-file")
        .arg(root.join(".config/nextest.toml"))
        .current_dir(fixture.path())
        .env("CARGO_TARGET_DIR", target.path());
    // The outer nextest run exports its own settings; the nested run must
    // read only the repository's configuration.
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("NEXTEST") {
            command.env_remove(name);
        }
    }
    let output = command.output().context("start cargo nextest")?;
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let line = |status: &str, test: &str| {
        report.lines().any(|line| {
            line.trim_start().starts_with(status) && line.ends_with(&format!("tests::{test}"))
        })
    };

    assert!(!output.status.success(), "a timed-out test fails the run");
    assert!(line("SLOW", "sleeps_past_the_slow_period"), "{report}");
    assert!(line("PASS", "sleeps_past_the_slow_period"), "{report}");
    assert!(
        line("TIMEOUT", "sleeps_past_the_terminate_limit"),
        "{report}"
    );
    assert!(!line("PASS", "sleeps_past_the_terminate_limit"), "{report}");
    Ok(())
}

/// Runs `cargo xtask quarantine` with `args` in `cwd`.
fn quarantine(cwd: &Path, args: &[&str]) -> Result<Output> {
    Command::new(env!("CARGO_BIN_EXE_xtask"))
        .arg("quarantine")
        .args(args)
        .current_dir(cwd)
        .output()
        .context("start the xtask binary")
}

/// A folder whose `tests/quarantine.json` holds `contents`.
fn quarantine_file(contents: &serde_json::Value) -> Result<TempDir> {
    let dir = TempDir::new()?;
    fs::create_dir_all(dir.path().join("tests"))?;
    fs::write(
        dir.path().join("tests/quarantine.json"),
        serde_json::to_string_pretty(contents)?,
    )?;
    Ok(dir)
}

fn entries(count: usize) -> serde_json::Value {
    let entries: Vec<serde_json::Value> = (0..count)
        .map(|index| {
            json!({
                "test_id": format!("flaky_{index}"),
                "backlog_ref": format!("FIXTURE-{index:04}"),
                "fix_by": "2026-12-31",
                "reason": "fails, then passes, on one revision",
            })
        })
        .collect();
    json!({ "entries": entries })
}

/// The exit status and standard output of `quarantine --filter` on a file
/// holding `contents`.
fn filter(contents: &serde_json::Value) -> Result<(Option<i32>, String)> {
    let dir = quarantine_file(contents)?;
    let output = quarantine(dir.path(), &["--filter"])?;
    Ok((output.status.code(), String::from_utf8(output.stdout)?))
}

#[test]
fn quarantine_filter_prints_all_for_zero_entries() -> Result<()> {
    assert_eq!(filter(&entries(0))?, (Some(0), "all()\n".to_owned()));
    Ok(())
}

#[test]
fn quarantine_filter_excludes_one_entry() -> Result<()> {
    assert_eq!(
        filter(&entries(1))?,
        (Some(0), "not (test(=flaky_0))\n".to_owned())
    );
    Ok(())
}

#[test]
fn quarantine_filter_excludes_two_entries() -> Result<()> {
    let contents = json!({ "entries": [
        { "test_id": "a", "backlog_ref": "FIXTURE-0001", "fix_by": "2026-12-31", "reason": "flaky" },
        { "test_id": "b", "backlog_ref": "FIXTURE-0002", "fix_by": "2026-12-31", "reason": "flaky" },
    ]});
    assert_eq!(
        filter(&contents)?,
        (Some(0), "not (test(=a) | test(=b))\n".to_owned())
    );
    Ok(())
}

#[test]
fn quarantine_filter_accepts_ten_entries() -> Result<()> {
    let (code, stdout) = filter(&entries(10))?;
    assert_eq!(code, Some(0));
    assert!(stdout.starts_with("not (test(=flaky_0) | "), "{stdout}");
    assert!(stdout.ends_with(" | test(=flaky_9))\n"), "{stdout}");
    Ok(())
}

#[test]
fn quarantine_filter_exits_1_at_eleven_entries() -> Result<()> {
    assert_eq!(filter(&entries(11))?, (Some(1), String::new()));
    Ok(())
}

#[test]
fn quarantine_filter_refuses_an_unknown_field() -> Result<()> {
    let mut contents = entries(1);
    contents["entries"][0]["owner"] = json!("someone");
    assert_eq!(filter(&contents)?, (Some(2), String::new()));
    let mut contents = entries(0);
    contents["version"] = json!(1);
    assert_eq!(filter(&contents)?, (Some(2), String::new()));
    Ok(())
}

#[test]
fn quarantine_filter_refuses_an_entry_without_a_field() -> Result<()> {
    for field in ["test_id", "backlog_ref", "fix_by", "reason"] {
        let mut contents = entries(1);
        let entry = contents["entries"][0]
            .as_object_mut()
            .context("an entry is an object")?;
        entry.remove(field);
        assert_eq!(filter(&contents)?, (Some(2), String::new()), "no {field}");
    }
    Ok(())
}

#[test]
fn quarantine_filter_exits_2_without_the_file_or_the_flag() -> Result<()> {
    let empty = TempDir::new()?;
    assert_eq!(
        quarantine(empty.path(), &["--filter"])?.status.code(),
        Some(2)
    );
    let dir = quarantine_file(&entries(0))?;
    assert_eq!(quarantine(dir.path(), &[])?.status.code(), Some(2));
    Ok(())
}

#[test]
fn quarantine_filter_reads_the_committed_empty_file() -> Result<()> {
    let root = workspace_root()?;
    let committed: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(root.join("tests/quarantine.json"))?)?;
    assert_eq!(committed, json!({ "entries": [] }));
    let output = quarantine(root, &["--filter"])?;
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(String::from_utf8(output.stdout)?, "all()\n");
    Ok(())
}

/// The files under `crates/*/src` and `crates/*/tests` of `root`, outside
/// each crate's `tests/e2e/` and `tests/live/`, that hold a binary-spawning
/// helper.
fn spawning_files(root: &Path) -> Result<Vec<PathBuf>> {
    // Built from parts so this file does not hold the needles it scans for.
    let needles = [["assert", "_cmd"].concat(), ["Hub", "::spawn"].concat()];
    let mut found = Vec::new();
    for crate_dir in fs::read_dir(root.join("crates"))? {
        let crate_dir = crate_dir?.path();
        let tests = crate_dir.join("tests");
        let allowed = [tests.join("e2e"), tests.join("live")];
        let mut stack = vec![crate_dir.join("src"), tests];
        while let Some(path) = stack.pop() {
            if allowed.contains(&path) {
                continue;
            }
            if path.is_dir() {
                for entry in fs::read_dir(&path)? {
                    stack.push(entry?.path());
                }
            } else if path.is_file() {
                let bytes = fs::read(&path)?;
                let text = String::from_utf8_lossy(&bytes);
                if needles.iter().any(|needle| text.contains(needle.as_str())) {
                    found.push(path.strip_prefix(root)?.to_path_buf());
                }
            }
        }
    }
    found.sort();
    Ok(found)
}

#[test]
fn spawn_confined_to_e2e_finds_no_spawning_helper_in_the_workspace() -> Result<()> {
    assert_eq!(spawning_files(workspace_root()?)?, Vec::<PathBuf>::new());
    Ok(())
}

#[test]
fn spawn_confined_to_e2e_flags_a_helper_outside_the_end_to_end_folders() -> Result<()> {
    let root = TempDir::new()?;
    let spawn = ["Hub", "::spawn()"].concat();
    let command = ["use ", "assert", "_cmd::Command;"].concat();
    let files = [
        ("crates/demo/src/lib.rs", spawn.as_str()),
        ("crates/demo/tests/cli.rs", command.as_str()),
        ("crates/demo/tests/e2e/main.rs", spawn.as_str()),
        ("crates/demo/tests/live/main.rs", command.as_str()),
        ("crates/demo/tests/plain.rs", "fn plain() {}"),
    ];
    for (path, contents) in files {
        let path = root.path().join(path);
        fs::create_dir_all(path.parent().context("a file has a parent")?)?;
        fs::write(path, contents)?;
    }
    assert_eq!(
        spawning_files(root.path())?,
        [
            PathBuf::from("crates/demo/src/lib.rs"),
            PathBuf::from("crates/demo/tests/cli.rs"),
        ]
    );
    Ok(())
}
