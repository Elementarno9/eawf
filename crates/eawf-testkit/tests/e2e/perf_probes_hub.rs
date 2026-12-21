//! The hub perf probes: each short run against the built `eawfd` gives one
//! JSON row with the check's pinned threshold and a measured value, each
//! row fails once its measurement is planted at the threshold, and the
//! probe binaries print that row and refuse a bad command line.
#![cfg(target_os = "linux")]

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use eawf_layout::{Class, Repo};
use eawf_testkit::perf::{Row, c1, c2, c3, c6, c7};
use serde_json::Value;

type TestResult = Result<(), Box<dyn Error>>;

/// The keys of a perf row, exactly.
const ROW_KEYS: [&str; 4] = ["check", "threshold", "measured", "outcome"];

/// The hub probe binaries and their check numbers.
const PROBES: [(&str, u8); 5] = [
    (env!("CARGO_BIN_EXE_perf-c1"), 1),
    (env!("CARGO_BIN_EXE_perf-c2"), 2),
    (env!("CARGO_BIN_EXE_perf-c3"), 3),
    (env!("CARGO_BIN_EXE_perf-c6"), 6),
    (env!("CARGO_BIN_EXE_perf-c7"), 7),
];

/// The thresholds of the check table of `cargo xtask perf`, by check
/// number, read from its source.
fn pinned_thresholds() -> Result<BTreeMap<u8, String>, Box<dyn Error>> {
    let source = fs::read_to_string(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../xtask/src/perf/checks.rs"),
    )?;
    let mut pinned = BTreeMap::new();
    for entry in source.split("number: ").skip(1) {
        let Some((number, rest)) = entry.split_once(',') else {
            continue;
        };
        let Some((_, rest)) = rest.split_once("threshold: \"") else {
            continue;
        };
        let Some((threshold, _)) = rest.split_once('"') else {
            continue;
        };
        pinned.insert(number.trim().parse()?, threshold.to_owned());
    }
    Ok(pinned)
}

/// Asserts that `line` is one JSON row of check `check` with `threshold`,
/// a measured value holding a number, and a pass or fail outcome, and
/// returns the row.
fn assert_row(line: &str, check: u8, threshold: &str) -> Result<Value, Box<dyn Error>> {
    assert_eq!(line.lines().count(), 1, "one line: {line}");
    let row: Value = serde_json::from_str(line)?;
    let keys: BTreeSet<&str> = row
        .as_object()
        .map(|object| object.keys().map(String::as_str).collect())
        .unwrap_or_default();
    assert_eq!(keys, ROW_KEYS.into(), "{line}");
    assert_eq!(row["check"], check, "{line}");
    assert_eq!(row["threshold"], threshold, "{line}");
    let measured = row["measured"].as_str().unwrap_or_default();
    assert!(
        measured.chars().any(|c| c.is_ascii_digit()) && !measured.starts_with("probe failed"),
        "a measured value: {line}"
    );
    assert!(
        row["outcome"] == "pass" || row["outcome"] == "fail",
        "{line}"
    );
    Ok(row)
}

fn outcome(row: &Row) -> Result<String, Box<dyn Error>> {
    let line: Value = serde_json::from_str(&row.line())?;
    Ok(line["outcome"].as_str().unwrap_or_default().to_owned())
}

// ------------------------------------------------------------ thresholds

#[test]
fn perf_probes_hub_thresholds_equal_the_perf_check_table() -> TestResult {
    let pinned = pinned_thresholds()?;
    let ours = [
        (c1::CHECK, c1::THRESHOLD),
        (c2::CHECK, c2::THRESHOLD),
        (c3::CHECK, c3::THRESHOLD),
        (c6::CHECK, c6::THRESHOLD),
        (c7::CHECK, c7::THRESHOLD),
    ];
    for (check, threshold) in ours {
        assert_eq!(
            pinned.get(&check).map(String::as_str),
            Some(threshold),
            "check {check}"
        );
    }
    assert_eq!(ours.map(|(check, _)| check), PROBES.map(|(_, check)| check));
    Ok(())
}

// ------------------------------------------------------------- check 1

#[test]
fn perf_probes_hub_c1_short_run_prints_one_measured_row() -> TestResult {
    let measured = c1::measure(2)?;
    assert_eq!(measured.repos, 2);
    assert!(measured.bind > Duration::ZERO);
    let row = assert_row(&c1::row(&measured).line(), 1, c1::THRESHOLD)?;
    assert_eq!(
        row["outcome"], "fail",
        "2 repositories are fewer than the spec's 10"
    );
    Ok(())
}

#[test]
fn perf_probes_hub_c1_bind_at_100_ms_fails_and_just_under_passes() -> TestResult {
    let at = |bind| c1::ColdBind {
        repos: c1::REPOS,
        bind,
    };
    assert_eq!(outcome(&c1::row(&at(Duration::from_millis(100))))?, "fail");
    assert_eq!(
        outcome(&c1::row(&at(Duration::from_micros(99_999))))?,
        "pass"
    );
    let fewer = c1::ColdBind {
        repos: c1::REPOS - 1,
        bind: Duration::from_millis(1),
    };
    assert_eq!(outcome(&c1::row(&fewer))?, "fail");
    Ok(())
}

// ------------------------------------------------------------- check 2

#[test]
fn perf_probes_hub_c2_short_run_on_a_generated_fixture_prints_one_measured_row() -> TestResult {
    let measured = c2::measure(&c2::Tree::Generated { records: 5 })?;
    assert!(measured.evicted > 0, "{measured:?}");
    assert!(measured.ready > Duration::ZERO);
    assert_row(&c2::row(&measured).line(), 2, c2::THRESHOLD)?;
    Ok(())
}

#[test]
fn perf_probes_hub_c2_short_run_on_a_shadow_import_evicts_and_serves_it() -> TestResult {
    let parent = tempfile::tempdir()?;
    let tree = parent.path().join("ABC");
    let repo = Repo {
        main_root: tree.clone(),
        class: Class::Managed,
    };
    if let Some(folder) = repo.decisions().parent() {
        fs::create_dir_all(folder)?;
    }
    fs::write(repo.decisions(), "")?;
    fs::write(
        repo.config(),
        "schema_version = \"2.0\"\n\n[project]\ncode = \"ABC\"\n",
    )?;
    let measured = c2::measure(&c2::Tree::Shadow(tree))?;
    assert_eq!(measured.evicted, 2, "{measured:?}");
    assert_eq!(measured.tree, "shadow import ABC");
    assert_row(&c2::row(&measured).line(), 2, c2::THRESHOLD)?;
    Ok(())
}

#[test]
fn perf_probes_hub_c2_ready_at_1_s_fails_and_just_under_passes() -> TestResult {
    let at = |ready, evicted| c2::Ready {
        tree: "generated fixture of 500 records".to_owned(),
        evicted,
        ready,
    };
    assert_eq!(outcome(&c2::row(&at(Duration::from_secs(1), 9)))?, "fail");
    assert_eq!(
        outcome(&c2::row(&at(Duration::from_micros(999_999), 9)))?,
        "pass"
    );
    assert_eq!(outcome(&c2::row(&at(Duration::from_millis(1), 0)))?, "fail");
    Ok(())
}

// ------------------------------------------------------------- check 3

#[test]
fn perf_probes_hub_c3_short_flood_prints_one_measured_row() -> TestResult {
    let measured = c3::measure(Duration::from_millis(400), 40)?;
    assert_eq!(measured.latencies.len(), 40);
    assert!(measured.appends > 0, "{measured:?}");
    assert!(measured.window >= Duration::from_millis(400));
    let row = assert_row(&c3::row(&measured).line(), 3, c3::THRESHOLD)?;
    assert_eq!(
        row["outcome"], "fail",
        "40 pings are fewer than the spec's 1,000"
    );
    Ok(())
}

#[test]
fn perf_probes_hub_c3_p99_at_10_ms_fails_and_just_under_passes() -> TestResult {
    // The nearest-rank p99 of 1,000 pings is the 990th fastest, so the
    // slowest 10 rank out and an 11th slow ping sets it.
    let flood = |slow| {
        let mut latencies = vec![Duration::from_millis(1); 989];
        latencies.extend([slow; 11]);
        c3::PingFlood {
            window: c3::WINDOW,
            latencies,
            appends: 100,
        }
    };
    assert_eq!(
        flood(Duration::from_millis(10)).p99(),
        Some(Duration::from_millis(10))
    );
    assert_eq!(
        outcome(&c3::row(&flood(Duration::from_millis(10))))?,
        "fail"
    );
    assert_eq!(
        outcome(&c3::row(&flood(Duration::from_micros(9_999))))?,
        "pass"
    );
    let mut no_writes = flood(Duration::from_millis(1));
    no_writes.appends = 0;
    assert_eq!(outcome(&c3::row(&no_writes))?, "fail");
    Ok(())
}

#[test]
fn perf_probes_hub_c3_p99_ranks_the_slowest_one_percent_out() {
    let mut latencies = vec![Duration::from_millis(1); 990];
    latencies.extend([Duration::from_secs(1); 10]);
    let flood = c3::PingFlood {
        window: c3::WINDOW,
        latencies,
        appends: 1,
    };
    assert_eq!(flood.p99(), Some(Duration::from_millis(1)));
}

#[test]
fn perf_probes_hub_c3_p99_of_no_ping_is_none_and_fails() -> TestResult {
    let silent = c3::PingFlood {
        window: c3::WINDOW,
        latencies: Vec::new(),
        appends: 1,
    };
    assert_eq!(silent.p99(), None);
    assert_eq!(outcome(&c3::row(&silent))?, "fail");
    Ok(())
}

// ------------------------------------------------------------- check 6

#[test]
fn perf_probes_hub_c6_short_idle_prints_one_measured_row() -> TestResult {
    let measured = c6::measure(2, Duration::from_millis(300))?;
    assert!(measured.unloaded_rss > 0, "{measured:?}");
    assert!(measured.loaded_rss > 0, "{measured:?}");
    let row = assert_row(&c6::row(&measured).line(), 6, c6::THRESHOLD)?;
    assert_eq!(
        row["outcome"], "fail",
        "300 ms is shorter than the spec's 10 minutes"
    );
    Ok(())
}

#[test]
fn perf_probes_hub_c6_each_limit_reached_fails_and_just_under_passes() -> TestResult {
    const MB: u64 = 1_000_000;
    let under = c6::Idle {
        repos: c6::REPOS,
        unloaded_rss: 30 * MB - 1,
        loaded_rss: 256 * MB - 1,
        idle: c6::IDLE,
        // 2.99 s of 600 s is 0.498%.
        cpu: Duration::from_millis(2_990),
    };
    assert_eq!(outcome(&c6::row(&under))?, "pass");
    let planted = [
        c6::Idle {
            unloaded_rss: 30 * MB,
            ..under
        },
        c6::Idle {
            loaded_rss: 256 * MB,
            ..under
        },
        c6::Idle {
            cpu: Duration::from_secs(3),
            ..under
        },
    ];
    for idle in planted {
        assert_eq!(outcome(&c6::row(&idle))?, "fail", "{idle:?}");
    }
    assert!(
        (c6::Idle {
            cpu: Duration::from_secs(3),
            ..under
        }
        .cpu_percent()
            - 0.5)
            .abs()
            < 1e-9
    );
    Ok(())
}

// ------------------------------------------------------------- check 7

#[test]
fn perf_probes_hub_c7_short_load_prints_one_measured_row() -> TestResult {
    let measured = c7::measure(2, Duration::from_millis(400))?;
    assert!(measured.workers > 0, "{measured:?}");
    assert_row(&c7::row(&measured).line(), 7, c7::THRESHOLD)?;
    Ok(())
}

#[test]
fn perf_probes_hub_c7_one_thread_or_watch_too_many_fails() -> TestResult {
    let within = c7::Threads {
        workers: 2,
        blocking_peak: 16,
        inotify_peak: 1,
        inotify_last: 1,
    };
    assert_eq!(outcome(&c7::row(&within))?, "pass");
    let planted = [
        c7::Threads {
            workers: 3,
            ..within
        },
        c7::Threads {
            blocking_peak: 17,
            ..within
        },
        c7::Threads {
            inotify_peak: 2,
            ..within
        },
        c7::Threads {
            inotify_peak: 0,
            inotify_last: 0,
            ..within
        },
    ];
    for threads in planted {
        assert_eq!(outcome(&c7::row(&threads))?, "fail", "{threads:?}");
    }
    Ok(())
}

// ------------------------------------------------------------- binaries

#[test]
fn perf_probes_hub_c1_binary_prints_one_row_from_the_bin_dir() -> TestResult {
    let eawfd = eawf_testkit::binary::eawfd()?;
    let output = Command::new(PROBES[0].0)
        .arg("--json")
        .env(
            "EAWF_PERF_BIN_DIR",
            eawfd.parent().ok_or("eawfd sits in a folder")?,
        )
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()?;
    let stdout = String::from_utf8(output.stdout)?;
    let row = assert_row(stdout.trim_end(), 1, c1::THRESHOLD)?;
    let expected = if row["outcome"] == "pass" { 0 } else { 1 };
    assert_eq!(output.status.code(), Some(expected), "{stdout}");
    Ok(())
}

#[test]
fn perf_probes_hub_binaries_refuse_a_bad_command_line_with_exit_2() -> TestResult {
    for (probe, check) in PROBES {
        let bare = Command::new(probe)
            .env("EAWF_PERF_BIN_DIR", "unused")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        assert_eq!(
            bare.status.code(),
            Some(2),
            "perf-c{check} with no argument"
        );
        assert!(bare.stdout.is_empty(), "perf-c{check} prints no row");
        let no_bin_dir = Command::new(probe)
            .arg("--json")
            .env_remove("EAWF_PERF_BIN_DIR")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        assert_eq!(
            no_bin_dir.status.code(),
            Some(2),
            "perf-c{check} without a bin dir"
        );
        assert!(no_bin_dir.stdout.is_empty(), "perf-c{check} prints no row");
    }
    Ok(())
}
