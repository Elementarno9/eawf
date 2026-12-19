//! The operation index against the frozen operation list of the contract
//! fixture, its counts and exemption lists, and the checked-in
//! `schemas/operations.json`.

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

use eawf_model::operations::{self, Idempotency, OPERATIONS, Operation};
use serde_json::Value;

const FIXTURE: &str = include_str!("data/contract-operations.txt");

/// One `name mutating idempotency` row per operation, as the fixture
/// spells it.
fn index_rows(index: &[Operation]) -> BTreeSet<String> {
    index
        .iter()
        .map(|operation| {
            let mutating = if operation.mutating { "yes" } else { "no" };
            format!(
                "{} {mutating} {}",
                operation.name,
                operation.idempotency.as_str()
            )
        })
        .collect()
}

/// Compares the index with a fixture text and names every row that only
/// one side holds.
fn compare_with_fixture(index: &[Operation], fixture: &str) -> Result<(), String> {
    let fixture_rows: BTreeSet<String> = fixture.lines().map(str::to_owned).collect();
    let index_rows = index_rows(index);
    let only_fixture: Vec<&String> = fixture_rows.difference(&index_rows).collect();
    let only_index: Vec<&String> = index_rows.difference(&fixture_rows).collect();
    if only_fixture.is_empty() && only_index.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "fixture rows not in the index: {only_fixture:?}; index rows not in the fixture: {only_index:?}"
        ))
    }
}

#[test]
fn operation_index_matches_contract() {
    assert_eq!(compare_with_fixture(&OPERATIONS, FIXTURE), Ok(()));
    assert_eq!(FIXTURE.lines().count(), 79);
    let fixture_names: BTreeSet<&str> = FIXTURE
        .lines()
        .filter_map(|line| line.split(' ').next())
        .collect();
    assert_eq!(
        fixture_names.len(),
        79,
        "the fixture names each operation once"
    );

    // The index is in name order with each name once, so a duplicate row
    // cannot hide behind the set comparison.
    let names: Vec<&str> = OPERATIONS.iter().map(|operation| operation.name).collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(names, sorted);

    // Fire proof: one operation more in the fixture, or job.start missing
    // from it, fails the comparison and names the operation.
    let extra = format!("{FIXTURE}hub.reboot yes key_required\n");
    let error = compare_with_fixture(&OPERATIONS, &extra).unwrap_err();
    assert!(error.contains("hub.reboot yes key_required"), "{error}");
    let missing = FIXTURE.replace("job.start yes key_required\n", "");
    assert_ne!(missing, FIXTURE);
    let error = compare_with_fixture(&OPERATIONS, &missing).unwrap_err();
    assert!(error.contains("job.start yes key_required"), "{error}");

    // A changed class is a difference on both sides.
    let changed = FIXTURE.replace(
        "hub.drain yes exempt_local_setup\n",
        "hub.drain yes key_required\n",
    );
    assert_ne!(changed, FIXTURE);
    let error = compare_with_fixture(&OPERATIONS, &changed).unwrap_err();
    assert!(
        error.contains("hub.drain yes key_required")
            && error.contains("hub.drain yes exempt_local_setup"),
        "{error}"
    );
    assert!(compare_with_fixture(&[], FIXTURE).is_err());
    assert_eq!(compare_with_fixture(&[], ""), Ok(()));
}

/// The frozen counts of an index: operations, mutating operations and
/// operations that require an `idempotency_key`.
fn counts(index: &[Operation]) -> (usize, usize, usize) {
    let mutating = index.iter().filter(|operation| operation.mutating).count();
    let keyed = index
        .iter()
        .filter(|operation| {
            matches!(
                operation.idempotency,
                Idempotency::KeyRequired | Idempotency::KeyRequiredRev
            )
        })
        .count();
    (index.len(), mutating, keyed)
}

/// The names of the operations whose class is one of `classes`.
fn names_of(index: &[Operation], classes: &[Idempotency]) -> BTreeSet<&'static str> {
    index
        .iter()
        .filter(|operation| classes.contains(&operation.idempotency))
        .map(|operation| operation.name)
        .collect()
}

/// Whether `name` reads as a Rust type name: an ASCII capital followed by
/// ASCII letters and digits.
fn is_type_name(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next().is_some_and(|first| first.is_ascii_uppercase())
        && chars.all(|rest| rest.is_ascii_alphanumeric())
}

#[test]
fn operation_index_counts() {
    assert_eq!(counts(&OPERATIONS), (79, 64, 55));
    let exempt = [Idempotency::ExemptHostEvent, Idempotency::ExemptLocalSetup];
    assert_eq!(
        names_of(&OPERATIONS, &exempt),
        BTreeSet::from([
            "host.event",
            "host.subagent.start",
            "host.subagent.stop",
            "hub.drain"
        ])
    );
    assert_eq!(
        names_of(&OPERATIONS, &[Idempotency::NaturalKey]),
        BTreeSet::from([
            "egress.request",
            "guard.judge",
            "host.spawn.join",
            "host.spawn.prepare",
            "path.request"
        ])
    );

    // Only a read carries no idempotency class, and every row names its
    // request and result types.
    for operation in OPERATIONS {
        assert_eq!(
            operation.mutating,
            operation.idempotency != Idempotency::None,
            "{operation:?}"
        );
        assert!(is_type_name(operation.request_type), "{operation:?}");
        assert!(is_type_name(operation.result_type), "{operation:?}");
    }
    assert!(!is_type_name(""));
    assert!(!is_type_name("jobStartParams"));
    assert!(!is_type_name("Vec<Finding>"));
    assert!(is_type_name("A"));

    // Fire proof: hub.drain demanding a key moves both a count and an
    // exemption list.
    let mut keyed_drain = OPERATIONS;
    let drain = keyed_drain
        .iter_mut()
        .find(|operation| operation.name == "hub.drain")
        .unwrap();
    drain.idempotency = Idempotency::KeyRequired;
    assert_eq!(counts(&keyed_drain), (79, 64, 56));
    assert!(!names_of(&keyed_drain, &exempt).contains("hub.drain"));
    assert_eq!(counts(&keyed_drain[1..]), (78, 63, 55));
    assert_eq!(counts(&[]), (0, 0, 0));
}

#[test]
fn operation_index_counts_match_checked_in_dump() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../schemas/operations.json");
    let checked_in = fs::read_to_string(path).unwrap();
    let rendered = operations::render();
    assert_eq!(
        checked_in, rendered,
        "schemas/operations.json differs from the index; run the schema dump test with EAWF_BLESS=1"
    );

    let value: Value = serde_json::from_str(&rendered).unwrap();
    let rows = value.as_array().unwrap();
    assert_eq!(rows.len(), 79);
    let job_start = rows.iter().find(|row| row["name"] == "job.start").unwrap();
    assert_eq!(
        job_start,
        &serde_json::json!({
            "idempotency": "key_required",
            "mutating": true,
            "name": "job.start",
            "request_type": "JobStartParams",
            "result_type": "JobStartAnswer"
        })
    );
    assert!(rendered.ends_with("]\n"));
}
