use eawf_release::{Channel, ManifestError, ManifestFields, ManifestSchema, ReleaseManifest};
use serde_json::{Value, json};

const SHA: &str = "0123456789abcdef0123456789abcdef01234567";
const TREE: &str = "89abcdef0123456789abcdef0123456789abcdef";

fn manifest() -> Value {
    json!({
        "schema": "eawf.release-manifest/1",
        "repository": "owner/name",
        "version": "0.1.0-dev.1",
        "channel": "prerelease",
        "sha": SHA,
        "tree": TREE,
        "milestone": "MLS-0200",
        "seal_sha256": format!("sha256:{}", "a".repeat(64)),
        "gate": {"workflow": "gate.yaml", "run_id": 12_345_678_901_u64, "run_attempt": 1},
        "artefacts": [
            {
                "name": "elementarno-eawf-linux-x64-0.1.0-dev.1.tgz",
                "target": "x86_64-unknown-linux-gnu",
                "bytes": 1024,
                "sha256": "b".repeat(64),
            },
            {
                "name": "elementarno-eawf-0.1.0-dev.1.tgz",
                "target": "npm",
                "bytes": 2048,
                "sha256": "c".repeat(64),
            },
        ],
        "npm": [
            {
                "name": "@elementarno/eawf",
                "version": "0.1.0-dev.1",
                "tarball": "elementarno-eawf-0.1.0-dev.1.tgz",
                "integrity": "sha512-AAAA",
            },
        ],
    })
}

fn read(value: &Value) -> Result<ReleaseManifest, ManifestError> {
    ReleaseManifest::from_json(&value.to_string())
}

fn with(field: &str, replacement: Value) -> Value {
    let mut value = manifest();
    value[field] = replacement;
    value
}

#[test]
fn release_manifest_schema_round_trips_every_field() {
    let input = manifest();
    let manifest = read(&input).expect("a valid manifest");
    let fields: &ManifestFields = manifest.fields();
    assert_eq!(fields.schema, ManifestSchema::V1);
    assert_eq!(fields.channel, Channel::Prerelease);
    assert_eq!(fields.gate.run_id, 12_345_678_901);
    assert_eq!(fields.artefacts.len(), 2);
    assert_eq!(fields.npm.len(), 1);
    assert_eq!(serde_json::to_value(&manifest).expect("serialises"), input);
}

#[test]
fn release_manifest_schema_writes_exactly_the_spec_fields() {
    let manifest = read(&manifest()).expect("a valid manifest");
    let value = serde_json::to_value(&manifest).expect("serialises");
    let keys = |value: &Value| -> Vec<String> {
        let mut keys: Vec<_> = value
            .as_object()
            .expect("an object")
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    };
    assert_eq!(
        keys(&value),
        [
            "artefacts",
            "channel",
            "gate",
            "milestone",
            "npm",
            "repository",
            "schema",
            "seal_sha256",
            "sha",
            "tree",
            "version",
        ]
    );
    assert_eq!(keys(&value["gate"]), ["run_attempt", "run_id", "workflow"]);
    assert_eq!(
        keys(&value["artefacts"][0]),
        ["bytes", "name", "sha256", "target"]
    );
    assert_eq!(
        keys(&value["npm"][0]),
        ["integrity", "name", "tarball", "version"]
    );
}

#[test]
fn release_manifest_schema_accepts_null_milestone_and_seal_and_empty_lists() {
    let mut value = manifest();
    value["milestone"] = Value::Null;
    value["seal_sha256"] = Value::Null;
    value["artefacts"] = json!([]);
    value["npm"] = json!([]);
    let manifest = read(&value).expect("a valid manifest");
    assert_eq!(manifest.fields().milestone, None);
    assert_eq!(manifest.fields().seal_sha256, None);
    assert_eq!(serde_json::to_value(&manifest).expect("serialises"), value);
}

#[test]
fn release_manifest_schema_accepts_a_stable_version() {
    let mut value = with("version", json!("0.1.0"));
    value["channel"] = json!("stable");
    let manifest = read(&value).expect("a valid manifest");
    assert_eq!(manifest.fields().channel, Channel::Stable);
}

#[test]
fn release_manifest_schema_refuses_unknown_fields_at_every_level() {
    let mut top = manifest();
    top["extra"] = json!(1);
    let mut gate = manifest();
    gate["gate"]["extra"] = json!(1);
    let mut artefact = manifest();
    artefact["artefacts"][0]["extra"] = json!(1);
    let mut npm = manifest();
    npm["npm"][0]["extra"] = json!(1);
    for value in [top, gate, artefact, npm] {
        assert!(
            matches!(read(&value), Err(ManifestError::Json(_))),
            "{value}"
        );
    }
}

#[test]
fn release_manifest_schema_refuses_missing_fields_including_nullable_ones() {
    for field in [
        "schema",
        "repository",
        "version",
        "channel",
        "sha",
        "tree",
        "milestone",
        "seal_sha256",
        "gate",
        "artefacts",
        "npm",
    ] {
        let mut value = manifest();
        value.as_object_mut().expect("an object").remove(field);
        assert!(
            matches!(read(&value), Err(ManifestError::Json(_))),
            "{field}"
        );
    }
}

#[test]
fn release_manifest_schema_refuses_another_schema_channel_or_version_text() {
    for value in [
        with("schema", json!("eawf.release-manifest/2")),
        with("channel", json!("beta")),
        with("version", json!("v0.1.0-dev.1")),
        with("version", json!("0.1")),
    ] {
        assert!(
            matches!(read(&value), Err(ManifestError::Json(_))),
            "{value}"
        );
    }
}

#[test]
fn release_manifest_schema_refuses_a_channel_the_version_does_not_imply() {
    let error = read(&with("channel", json!("stable"))).expect_err("a mismatch");
    assert!(matches!(
        error,
        ManifestError::ChannelMismatch {
            channel: Channel::Stable,
            implied: Channel::Prerelease,
            ..
        }
    ));

    let mut value = with("version", json!("0.1.0"));
    value["channel"] = json!("prerelease");
    let error = read(&value).expect_err("a mismatch");
    assert!(matches!(
        error,
        ManifestError::ChannelMismatch {
            channel: Channel::Prerelease,
            implied: Channel::Stable,
            ..
        }
    ));
}

#[test]
fn release_manifest_schema_refuses_a_sha_or_tree_that_is_not_40_lowercase_hex() {
    let bad = [
        String::new(),
        SHA[..39].to_owned(),
        format!("{SHA}0"),
        SHA.to_uppercase(),
        format!("{}g", &SHA[..39]),
        format!(" {}", &SHA[..39]),
    ];
    for field in ["sha", "tree"] {
        for value in &bad {
            let error = read(&with(field, json!(value))).expect_err("a bad object id");
            assert!(
                matches!(
                    &error,
                    ManifestError::ObjectIdInvalid { field: named, value: given }
                        if *named == field && given == value
                ),
                "{field} {value:?}: {error:?}"
            );
        }
    }
}

#[test]
fn release_manifest_schema_new_checks_fields_built_in_code() {
    let fields: ManifestFields = serde_json::from_value(manifest()).expect("fields");
    assert!(ReleaseManifest::new(fields.clone()).is_ok());
    let mismatched = ManifestFields {
        channel: Channel::Stable,
        ..fields
    };
    assert!(matches!(
        ReleaseManifest::new(mismatched),
        Err(ManifestError::ChannelMismatch { .. })
    ));
}
