//! The JSON Schema of the `AgentReport` a worker ends its Run with, in the
//! forms the worker programs accept.
//!
//! Each program checks the schema before its session starts and ends when it
//! does not know a keyword, so a form it refuses fails every Run on it.

use serde_json::{Value, json};

/// Returns the schema as Claude Code accepts it: the model's schema without
/// `$schema`, whose draft Claude Code cannot look up.
pub(crate) fn claude() -> Value {
    let mut schema = eawf_model::schema::schemas()["AgentReport"]
        .as_value()
        .clone();
    if let Some(root) = schema.as_object_mut() {
        root.remove("$schema");
    }
    schema
}

/// Returns the schema as the Codex service accepts it for a strict output.
///
/// An optional property already admits `null`, and the alternatives of each
/// `oneOf` exclude one another, so an answer that matches this form also
/// matches the model's schema.
pub(crate) fn codex() -> Value {
    let mut schema = claude();
    make_strict(&mut schema);
    schema
}

/// Rewrites `schema` for the service, which refuses an object that leaves a
/// property out of `required`, `oneOf`, and a `$ref` with a sibling.
fn make_strict(schema: &mut Value) {
    match schema {
        Value::Object(node) => {
            if let Some(Value::Object(properties)) = node.get("properties") {
                let names: Vec<Value> = properties.keys().cloned().map(Value::String).collect();
                node.insert("required".to_owned(), Value::Array(names));
            }
            if let Some(alternatives) = node.remove("oneOf") {
                node.insert("anyOf".to_owned(), alternatives);
            }
            if node.len() > 1
                && let Some(reference) = node.remove("$ref")
            {
                node.insert("anyOf".to_owned(), json!([{ "$ref": reference }]));
            }
            node.values_mut().for_each(make_strict);
        }
        Value::Array(items) => items.iter_mut().for_each(make_strict),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use eawf_model::urn::{EntityKey, Urn, UrnTarget};
    use eawf_model::worker::{AgentReport, Verdict};
    use serde_json::{Value, json};

    use super::{claude, codex};

    /// The model's own schema of the report.
    fn model() -> Value {
        eawf_model::schema::schemas()["AgentReport"]
            .as_value()
            .clone()
    }

    /// Every rule of the Codex service that `schema` breaks, with the path
    /// of the node that breaks it.
    fn strict_breaches(schema: &Value, path: &str) -> Vec<String> {
        let mut breaches = Vec::new();
        match schema {
            Value::Object(node) => {
                if let Some(Value::Object(properties)) = node.get("properties") {
                    let required = node.get("required").and_then(Value::as_array);
                    breaches.extend(
                        properties
                            .keys()
                            .filter(|name| {
                                required.is_none_or(|required| !required.contains(&json!(name)))
                            })
                            .map(|name| format!("{path}: {name} is not required")),
                    );
                    if node.get("additionalProperties") != Some(&json!(false)) {
                        breaches.push(format!("{path}: open object"));
                    }
                }
                if node.contains_key("oneOf") {
                    breaches.push(format!("{path}: oneOf"));
                }
                if node.contains_key("$ref") && node.len() > 1 {
                    breaches.push(format!("{path}: $ref with a sibling"));
                }
                for (key, value) in node {
                    breaches.extend(strict_breaches(value, &format!("{path}/{key}")));
                }
            }
            Value::Array(items) => {
                for (index, item) in items.iter().enumerate() {
                    breaches.extend(strict_breaches(item, &format!("{path}/{index}")));
                }
            }
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
        breaches
    }

    #[test]
    fn report_schema_for_claude_names_no_draft() {
        assert!(model().get("$schema").is_some(), "the model names one");
        let mut expected = model();
        expected.as_object_mut().unwrap().remove("$schema");
        assert_eq!(claude(), expected);
    }

    #[test]
    fn report_schema_for_codex_keeps_the_rules_of_a_strict_output() {
        assert_eq!(strict_breaches(&codex(), ""), Vec::<String>::new());
        let breaches = strict_breaches(&model(), "").join("\n");
        for rule in [
            "question_set is not required",
            "oneOf",
            "$ref with a sibling",
        ] {
            assert!(breaches.contains(rule), "{rule}: {breaches}");
        }
    }

    #[test]
    fn report_with_every_optional_field_null_is_read() -> Result<(), Box<dyn Error>> {
        let scope = Urn::new(UrnTarget::Entity {
            workspace: "DEMO".parse()?,
            project: "DEMO".parse()?,
            repository: "DEMO".parse()?,
            key: EntityKey::Task("DEMO-0001".parse()?),
        })?;
        let report: AgentReport = serde_json::from_value(json!({
            "verdict": "blocked", "criteria": [], "changed_paths": [], "artifacts": [],
            "followups": [], "summary": "One question.",
            "question_set": {
                "key": "QSET-0001", "revision": 1, "title": "A question",
                "scope_ref": scope, "intro": null,
                "asked_by": {"principal": "OP-0001", "run": null},
                "questions": ["ACT-0001"], "bulk": {"all_recommended": false}
            }
        }))?;
        assert_eq!(report.verdict, Verdict::Blocked);
        assert!(
            report
                .question_set
                .ok_or("no question set")?
                .intro
                .is_none()
        );
        Ok(())
    }
}
