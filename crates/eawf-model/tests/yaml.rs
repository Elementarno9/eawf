//! The rules YAML loader: the refused features with their lines, the core
//! schema booleans, closed fields and a valid document.

use eawf_model::error::{ErrorCode, ExitCode};
use eawf_model::yaml::{RefusedFeature, YamlError, from_str};
use serde::Deserialize;

/// A closed stand-in for a rules record.
#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    name: String,
    enabled: bool,
    answer: Option<String>,
    text: Option<String>,
    folded: Option<String>,
    #[serde(default)]
    items: Vec<Item>,
    #[serde(default)]
    matrix: Vec<Vec<u32>>,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
struct Item {
    name: String,
    tags: Vec<String>,
}

fn load(text: &str) -> Result<Document, YamlError> {
    from_str("rules.yaml", text)
}

/// Asserts a feature refusal: its line, feature, code, exit and message.
/// The refusal fixtures end in `.txt` so the pre-commit YAML check, which
/// rejects some of the same features, leaves them alone.
fn assert_refused(error: &YamlError, line: usize, feature: RefusedFeature, message: &str) {
    assert_eq!(
        *error,
        YamlError::FeatureRefused {
            file: "rules.yaml".to_owned(),
            line,
            feature,
        }
    );
    assert_eq!(error.code(), ErrorCode::RulesYamlFeatureRefused);
    assert_eq!(error.code().exit(), Some(ExitCode::ValidationError));
    assert_eq!(error.to_string(), message);
}

#[test]
fn yaml_refuses_features_anchor_on_its_line() {
    assert_refused(
        &load(include_str!("fixtures/yaml/anchor.yaml.txt")).unwrap_err(),
        3,
        RefusedFeature::Anchor,
        "rules_yaml_feature_refused: rules.yaml:3 uses a YAML anchor",
    );
}

#[test]
fn yaml_refuses_features_alias_on_its_line() {
    assert_refused(
        &load(include_str!("fixtures/yaml/alias.yaml.txt")).unwrap_err(),
        5,
        RefusedFeature::Alias,
        "rules_yaml_feature_refused: rules.yaml:5 uses a YAML alias",
    );
}

#[test]
fn yaml_refuses_features_merge_key_on_its_line() {
    assert_refused(
        &load(include_str!("fixtures/yaml/merge-key.yaml.txt")).unwrap_err(),
        4,
        RefusedFeature::MergeKey,
        "rules_yaml_feature_refused: rules.yaml:4 uses a YAML merge key",
    );
}

#[test]
fn yaml_refuses_features_tag_on_its_line() {
    assert_refused(
        &load(include_str!("fixtures/yaml/tag.yaml.txt")).unwrap_err(),
        6,
        RefusedFeature::Tag,
        "rules_yaml_feature_refused: rules.yaml:6 uses a YAML tag",
    );
}

#[test]
fn yaml_refuses_features_standard_tag_on_a_scalar() {
    assert_refused(
        &load("name: !!str plain\nenabled: true\n").unwrap_err(),
        1,
        RefusedFeature::Tag,
        "rules_yaml_feature_refused: rules.yaml:1 uses a YAML tag",
    );
}

#[test]
fn yaml_refuses_features_anchor_on_the_first_line() {
    assert_refused(
        &load("&doc\nname: x\nenabled: true\n").unwrap_err(),
        1,
        RefusedFeature::Anchor,
        "rules_yaml_feature_refused: rules.yaml:1 uses a YAML anchor",
    );
}

#[test]
fn yaml_refuses_features_merge_key_in_a_nested_sequence_mapping() {
    assert_refused(
        &load("name: x\nenabled: true\nitems:\n  - name: a\n    tags: []\n  - <<: {name: b}\n")
            .unwrap_err(),
        6,
        RefusedFeature::MergeKey,
        "rules_yaml_feature_refused: rules.yaml:6 uses a YAML merge key",
    );
}

#[test]
fn yaml_refuses_features_not_a_merge_key_value() {
    let document = load("name: <<\nenabled: false\n").unwrap();
    assert_eq!(document.name, "<<");
}

#[test]
fn yaml_refuses_features_not_a_quoted_merge_key() {
    // A quoted `<<` is an ordinary key, which the closed type does not know.
    let error = load("name: x\nenabled: true\n\"<<\": {}\n").unwrap_err();
    assert!(
        matches!(error, YamlError::Invalid { line: Some(3), .. }),
        "{error:?}"
    );
}

#[test]
fn yaml_core_schema_refuses_yes_for_a_bool() {
    let error = load("name: x\nenabled: yes\n").unwrap_err();
    assert!(
        matches!(error, YamlError::Invalid { line: Some(2), .. }),
        "{error:?}"
    );
    assert_eq!(error.code(), ErrorCode::SchemaValidationFailed);
    assert_eq!(error.code().exit(), Some(ExitCode::ValidationError));
}

#[test]
fn yaml_core_schema_loads_true_and_false_for_a_bool() {
    for (spelling, value) in [("true", true), ("True", true), ("FALSE", false)] {
        let document = load(&format!("name: x\nenabled: {spelling}\n")).unwrap();
        assert_eq!(document.enabled, value, "{spelling}");
    }
}

#[test]
fn yaml_core_schema_reads_no_as_a_string() {
    let document = load("name: no\nenabled: true\nanswer: no\n").unwrap();
    assert_eq!(document.name, "no");
    assert_eq!(document.answer.as_deref(), Some("no"));
}

#[test]
fn yaml_core_schema_refuses_an_unknown_field_naming_it_and_its_line() {
    let error = load("name: x\nenabled: true\n\nsurprise: 1\n").unwrap_err();
    assert!(
        matches!(
            &error,
            YamlError::Invalid { file, line: Some(4), message }
                if file == "rules.yaml" && message.contains("surprise")
        ),
        "{error:?}"
    );
    assert!(
        error
            .to_string()
            .starts_with("schema_validation_failed: rules.yaml:4 "),
        "{error}"
    );
}

#[test]
fn yaml_core_schema_refuses_a_missing_field() {
    let error = load("name: x\n").unwrap_err();
    assert!(
        matches!(&error, YamlError::Invalid { message, .. } if message.contains("enabled")),
        "{error:?}"
    );
}

#[test]
fn yaml_core_schema_refuses_empty_text() {
    let error = load("").unwrap_err();
    assert!(matches!(error, YamlError::Invalid { .. }), "{error:?}");
}

#[test]
fn yaml_core_schema_refuses_broken_syntax_with_its_line() {
    let error = load("name: x\nenabled: true\nitems: [unclosed\n").unwrap_err();
    assert!(
        matches!(error, YamlError::Invalid { line: Some(_), .. }),
        "{error:?}"
    );
}

#[test]
fn yaml_core_schema_loads_block_scalars_and_nested_lists() {
    let document = load(include_str!("fixtures/yaml/valid.yaml")).unwrap();
    assert_eq!(
        document,
        Document {
            name: "valid".to_owned(),
            enabled: true,
            answer: Some("no".to_owned()),
            text: Some("First line.\nSecond line.\n".to_owned()),
            folded: Some("One paragraph over two lines.".to_owned()),
            items: vec![
                Item {
                    name: "first".to_owned(),
                    tags: vec!["alpha".to_owned(), "beta".to_owned()],
                },
                Item {
                    name: "second".to_owned(),
                    tags: Vec::new(),
                },
            ],
            matrix: vec![vec![1, 2], vec![3, 4]],
        }
    );
}

#[test]
fn yaml_core_schema_loads_the_repository_rules_file() {
    let rules: serde_json::Value =
        from_str(".ea/rules.yaml", include_str!("../../../.ea/rules.yaml")).unwrap();
    assert_eq!(rules["schema_version"], 1);
    assert!(
        rules["rules"]
            .as_array()
            .is_some_and(|rules| !rules.is_empty())
    );
}
