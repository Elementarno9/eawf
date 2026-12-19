//! The key grammars, the parsed equality and canonical display of URNs,
//! approval matching over parsed URNs, and the scan that keeps URN literals
//! inside the one constructor.

use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};

use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::keys::{
    BatchKey, CriterionKey, DecisionKey, Digest, FindingKey, JobKey, KeyKind, MilestoneKey,
    OperatorKey, PlanRevisionKey, ProjectCode, QuestionKey, QuestionSetKey, RunKey, SettingLeaf,
    TaskKey, TrackKey,
};
use eawf_model::urn::{EntityKey, Urn, UrnError, UrnTarget, approves};

const DIGEST: &str = "sha256:9f2c0a1b2c3d4e5f60718293a4b5c6d7e8f90a1b2c3d4e5f60718293a4b5c6d7";

fn kind_of<K: std::str::FromStr<Err = eawf_model::keys::KeyError>>(value: &str) -> Option<KeyKind> {
    value.parse::<K>().err().map(|error| error.kind)
}

#[test]
fn keys_grammar_parses_every_spec_example() {
    assert_eq!(
        MilestoneKey::try_from("MLS-0012".to_owned())
            .unwrap()
            .as_str(),
        "MLS-0012"
    );
    assert_eq!(
        "BAT-0043".parse::<BatchKey>().unwrap().to_string(),
        "BAT-0043"
    );
    assert_eq!(
        "ABC-0141".parse::<TaskKey>().unwrap().to_string(),
        "ABC-0141"
    );
    assert_eq!(
        "PRV-0031".parse::<PlanRevisionKey>().unwrap().to_string(),
        "PRV-0031"
    );
    assert_eq!("D17".parse::<DecisionKey>().unwrap().to_string(), "D17");
    assert_eq!(
        "TRK-CORE".parse::<TrackKey>().unwrap().to_string(),
        "TRK-CORE"
    );
    assert_eq!("c2".parse::<CriterionKey>().unwrap().to_string(), "c2");
    assert_eq!(
        "ACT-0007".parse::<QuestionKey>().unwrap().to_string(),
        "ACT-0007"
    );
    assert_eq!(
        "QSET-0001".parse::<QuestionSetKey>().unwrap().to_string(),
        "QSET-0001"
    );
    assert_eq!(
        "OP-0001".parse::<OperatorKey>().unwrap().to_string(),
        "OP-0001"
    );
    assert_eq!(
        "RUN-00002501".parse::<RunKey>().unwrap().to_string(),
        "RUN-00002501"
    );
    assert_eq!(
        "JOB-0007".parse::<JobKey>().unwrap().to_string(),
        "JOB-0007"
    );
    assert_eq!("R2-01".parse::<FindingKey>().unwrap().to_string(), "R2-01");
    assert_eq!(DIGEST.parse::<Digest>().unwrap().to_string(), DIGEST);
    assert_eq!("ABC".parse::<ProjectCode>().unwrap().to_string(), "ABC");
    assert_eq!(
        "accounts.claude.auth"
            .parse::<SettingLeaf>()
            .unwrap()
            .to_string(),
        "accounts.claude.auth"
    );
}

#[test]
fn keys_grammar_refuses_malformed_keys_naming_the_kind() {
    let run = "RUN-0001".parse::<RunKey>().unwrap_err();
    assert_eq!(run.kind, KeyKind::Run);
    assert!(run.to_string().contains("Run key"), "{run}");
    assert_eq!(kind_of::<MilestoneKey>("MLS-12"), Some(KeyKind::Milestone));
    assert_eq!(kind_of::<TaskKey>("abc-0141"), Some(KeyKind::Task));
    let code_17 = "ABCDEFGHIJKLMNOPQ";
    assert_eq!(code_17.len(), 17);
    let refused = code_17.parse::<ProjectCode>().unwrap_err();
    assert_eq!(refused.kind, KeyKind::ProjectCode);
    assert!(refused.to_string().contains("project code"), "{refused}");
    assert_eq!(
        kind_of::<TaskKey>(&format!("{code_17}-0001")),
        Some(KeyKind::Task)
    );
    let upper = DIGEST.replace("9f2c", "9F2C");
    let digest = upper.parse::<Digest>().unwrap_err();
    assert_eq!(digest.kind, KeyKind::Digest);
    assert!(digest.to_string().contains("digest"), "{digest}");
}

#[test]
fn keys_grammar_holds_its_boundaries() {
    // Project codes are 2 to 16 characters.
    assert_eq!(kind_of::<ProjectCode>("A"), Some(KeyKind::ProjectCode));
    assert_eq!(kind_of::<ProjectCode>("AB"), None);
    assert_eq!(kind_of::<ProjectCode>("ABCDEFGHIJKLMNOP"), None);
    assert_eq!(kind_of::<ProjectCode>("1BC"), Some(KeyKind::ProjectCode));
    assert_eq!(kind_of::<ProjectCode>(""), Some(KeyKind::ProjectCode));
    // A Task key's project may hold hyphens; the number is the last part.
    let hyphenated: TaskKey = "AO-BOT-0001".parse().unwrap();
    assert_eq!(hyphenated.project(), "AO-BOT");
    assert_eq!(kind_of::<TaskKey>("ABC-00141"), Some(KeyKind::Task));
    assert_eq!(kind_of::<TaskKey>("ABC0141"), Some(KeyKind::Task));
    // Fixed widths are exact on both sides.
    assert_eq!(kind_of::<RunKey>("RUN-000025011"), Some(KeyKind::Run));
    assert_eq!(
        kind_of::<MilestoneKey>("MLS-00012"),
        Some(KeyKind::Milestone)
    );
    assert_eq!(kind_of::<MilestoneKey>(""), Some(KeyKind::Milestone));
    assert_eq!(
        kind_of::<QuestionSetKey>("QSET-001"),
        Some(KeyKind::QuestionSet)
    );
    // Unpadded numbers have one spelling.
    assert_eq!(kind_of::<DecisionKey>("D017"), Some(KeyKind::Decision));
    assert_eq!(kind_of::<DecisionKey>("D0"), Some(KeyKind::Decision));
    assert_eq!(kind_of::<DecisionKey>("D"), Some(KeyKind::Decision));
    assert_eq!(kind_of::<CriterionKey>("C2"), Some(KeyKind::Criterion));
    assert_eq!(kind_of::<FindingKey>("R2-1"), Some(KeyKind::Finding));
    assert_eq!(kind_of::<FindingKey>("R0-01"), Some(KeyKind::Finding));
    assert_eq!(kind_of::<FindingKey>("R12-10"), None);
    // Track names are 2 to 32 characters.
    assert_eq!(kind_of::<TrackKey>("TRK-A"), Some(KeyKind::Track));
    assert_eq!(
        kind_of::<TrackKey>(&format!("TRK-{}", "A".repeat(32))),
        None
    );
    assert_eq!(
        kind_of::<TrackKey>(&format!("TRK-{}", "A".repeat(33))),
        Some(KeyKind::Track)
    );
    assert_eq!(kind_of::<TrackKey>("TRK-core"), Some(KeyKind::Track));
    // A digest is exactly 64 hex digits.
    assert_eq!(
        kind_of::<Digest>(&DIGEST[..DIGEST.len() - 1]),
        Some(KeyKind::Digest)
    );
    assert_eq!(
        kind_of::<Digest>(&format!("{DIGEST}0")),
        Some(KeyKind::Digest)
    );
    assert_eq!(
        kind_of::<Digest>(&DIGEST.replace("sha256:", "sha1:")),
        Some(KeyKind::Digest)
    );
    // Setting leaves are dotted lowercase segments.
    assert_eq!(kind_of::<SettingLeaf>("approvals.accept"), None);
    assert_eq!(
        kind_of::<SettingLeaf>("approvals..accept"),
        Some(KeyKind::SettingLeaf)
    );
    assert_eq!(
        kind_of::<SettingLeaf>("Approvals.accept"),
        Some(KeyKind::SettingLeaf)
    );
    assert_eq!(kind_of::<SettingLeaf>(""), Some(KeyKind::SettingLeaf));
}

#[test]
fn keys_grammar_serialises_keys_as_plain_strings() {
    let key: MilestoneKey = "MLS-0012".parse().unwrap();
    assert_eq!(serde_json::to_string(&key).unwrap(), r#""MLS-0012""#);
    assert_eq!(
        serde_json::from_str::<MilestoneKey>(r#""MLS-0012""#).unwrap(),
        key
    );
    let refused = serde_json::from_str::<MilestoneKey>(r#""MLS-12""#).unwrap_err();
    assert!(refused.is_data(), "{refused:?}");
    let schema = serde_json::to_value(schemars::schema_for!(MilestoneKey)).unwrap();
    assert_eq!(schema["type"], "string");
}

fn hash_of(urn: &Urn) -> u64 {
    let mut hasher = DefaultHasher::new();
    urn.hash(&mut hasher);
    hasher.finish()
}

#[test]
fn urn_parsed_equality_makes_two_spellings_one_value() {
    let collapsed: Urn = "eawf://ABC/task/ABC-0141".parse().unwrap();
    let five_slot: Urn = "eawf://ABC/ABC/ABC/task/ABC-0141".parse().unwrap();
    assert_eq!(collapsed, five_slot);
    assert_eq!(hash_of(&collapsed), hash_of(&five_slot));
    assert_eq!(collapsed.to_string(), "eawf://ABC/task/ABC-0141");
    assert_eq!(five_slot.to_string(), "eawf://ABC/task/ABC-0141");

    let other_workspace: Urn = "eawf://WS/ABC/ABC/task/ABC-0141".parse().unwrap();
    assert_eq!(
        other_workspace.to_string(),
        "eawf://WS/ABC/ABC/task/ABC-0141"
    );
    assert_ne!(other_workspace, collapsed);

    let json = serde_json::to_string(&five_slot).unwrap();
    assert_eq!(json, r#""eawf://ABC/task/ABC-0141""#);
    assert_eq!(serde_json::from_str::<Urn>(&json).unwrap(), collapsed);
}

#[test]
fn urn_parsed_equality_refuses_a_key_of_another_kind() {
    let refused = "eawf://ABC/task/MLS-0001".parse::<Urn>().unwrap_err();
    assert!(
        matches!(&refused, UrnError::KindMismatch { kind: KeyKind::Task, key } if key == "MLS-0001"),
        "{refused:?}"
    );
    assert_eq!(refused.code(), ErrorCode::IdentityKindMismatch);
    assert_eq!(refused.code().exit(), Some(ExitCode::UserError));

    let milestone = "eawf://ABC/milestone/ABC-0141".parse::<Urn>().unwrap_err();
    assert!(matches!(
        milestone,
        UrnError::KindMismatch {
            kind: KeyKind::Milestone,
            ..
        }
    ));
    let job = "urn:eawf:job:JOB-7".parse::<Urn>().unwrap_err();
    assert!(matches!(
        job,
        UrnError::KindMismatch {
            kind: KeyKind::Job,
            ..
        }
    ));

    let foreign_task = UrnTarget::Entity {
        workspace: "ABC".parse().unwrap(),
        project: "ABC".parse().unwrap(),
        repository: "ABC".parse().unwrap(),
        key: EntityKey::Task("DEF-0001".parse().unwrap()),
    };
    let foreign = Urn::new(foreign_task).unwrap_err();
    assert_eq!(foreign.code(), ErrorCode::IdentityKindMismatch);
}

#[test]
fn urn_parsed_equality_round_trips_local_and_repository_forms() {
    for spelling in [
        "urn:eawf:job:JOB-0007",
        "eawf://ABC",
        "urn:eawf:setting:accounts.claude.auth",
        "eawf://ABC/plan-revision/PRV-0031",
        "eawf://ABC/question-set/QSET-0001",
        "eawf://ABC/run/RUN-00002501",
        "eawf://ABC/track/TRK-CORE",
        "eawf://ABC/decision/D17",
        "eawf://ABC/question/ACT-0007",
        "eawf://ABC/batch/BAT-0043",
        "eawf://ABC/milestone/MLS-0012",
    ] {
        let urn: Urn = spelling.parse().unwrap();
        assert_eq!(urn.to_string(), spelling);
    }
}

#[test]
fn urn_parsed_equality_refuses_malformed_strings() {
    for spelling in [
        "",
        "eawf://",
        "eawf://ABC/task",
        "eawf://ABC/ABC/task/ABC-0141",
        "eawf://ABC/ABC/_/task/ABC-0141",
        "eawf://ABC/epic/ABC-0141",
        "eawf://abc/task/ABC-0141",
        "eawf://ABC/task/ABC-0141/",
        "https://ABC/task/ABC-0141",
        "urn:eawf:task:ABC-0141",
    ] {
        let refused = spelling.parse::<Urn>().unwrap_err();
        assert!(
            matches!(refused, UrnError::Malformed { .. }),
            "{spelling}: {refused:?}"
        );
        assert_eq!(refused.code(), ErrorCode::SchemaValidationFailed);
    }
    let leaf = "urn:eawf:setting:Accounts".parse::<Urn>().unwrap_err();
    assert!(matches!(
        leaf,
        UrnError::KindMismatch {
            kind: KeyKind::SettingLeaf,
            ..
        }
    ));
}

#[test]
fn urn_approval_compares_parsed_refs() {
    // The signature takes parsed values; a string does not type-check.
    let compare: fn(&Urn, &Urn) -> bool = approves;
    let spellings = [
        "eawf://ABC/plan-revision/PRV-0031",
        "eawf://ABC/ABC/ABC/plan-revision/PRV-0031",
    ];
    for answer in spellings {
        let answer_subject: Urn = answer.parse().unwrap();
        for candidate in spellings {
            assert!(
                compare(&answer_subject, &candidate.parse().unwrap()),
                "{answer} {candidate}"
            );
        }
        for number in [1_u32, 30, 32, 310, 9999] {
            let other: Urn = format!("eawf://ABC/plan-revision/PRV-{number:04}")
                .parse()
                .unwrap();
            assert!(
                !compare(&answer_subject, &other),
                "{answer} approved {other}"
            );
        }
        let other_workspace: Urn = "eawf://WS/ABC/ABC/plan-revision/PRV-0031".parse().unwrap();
        assert!(!compare(&answer_subject, &other_workspace));
    }
}

const URN_LITERALS: [&str; 2] = ["eawf://", "urn:eawf:"];
const ALLOWED: &str = "crates/eawf-model/src/urn.rs";

/// Collects every `.rs` file under `dir`, recursively.
fn rust_files(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            rust_files(&path, files)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
    Ok(())
}

/// Whether `line` holds a URN literal inside a string: an odd number of
/// unescaped double quotes before it on the same line.
fn holds_urn_literal(line: &str) -> bool {
    URN_LITERALS.iter().any(|needle| {
        line.match_indices(needle).any(|(at, _)| {
            let before = &line[..at];
            let quotes = before
                .match_indices('"')
                .filter(|(i, _)| !before[..*i].ends_with('\\'));
            quotes.count() % 2 == 1
        })
    })
}

/// Returns `path:line` of every URN string literal in a `.rs` file under
/// `<root>/crates/*/src/`, outside the one allowed file.
fn hand_built_urns(root: &Path) -> io::Result<Vec<String>> {
    let mut files = Vec::new();
    for member in fs::read_dir(root.join("crates"))? {
        let src = member?.path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files)?;
        }
    }
    files.sort();
    let mut sites = Vec::new();
    let mut allowed_hits = 0;
    for file in files {
        let relative = file
            .strip_prefix(root)
            .unwrap_or(&file)
            .to_string_lossy()
            .replace('\\', "/");
        for (index, line) in fs::read_to_string(&file)?.lines().enumerate() {
            if holds_urn_literal(line) {
                if relative == ALLOWED {
                    allowed_hits += 1;
                } else {
                    sites.push(format!("{relative}:{}", index + 1));
                }
            }
        }
    }
    if allowed_hits == 0 {
        sites.push(format!(
            "{ALLOWED}: no URN literal, so the scan read the wrong tree"
        ));
    }
    Ok(sites)
}

#[test]
fn urn_single_constructor_holds_in_the_workspace() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    assert_eq!(hand_built_urns(&root).unwrap(), Vec::<String>::new());
}

#[test]
fn urn_single_constructor_reports_a_hand_built_urn() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/urn-scan");
    assert_eq!(
        hand_built_urns(&fixture).unwrap(),
        vec!["crates/eawf-hub/src/lib.rs:4".to_owned()]
    );
}
