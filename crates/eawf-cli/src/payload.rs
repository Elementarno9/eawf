//! Payload verbs: the verbs that read their request from `--from-spec`.
//! Each takes `--example`, which prints one minimal valid request built
//! from the request type and sends nothing, and `--check`, which
//! validates the file against the request schema, every violation with
//! its field path, and then reads it as the request type.

use std::fmt::Display;
use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use eawf_model::error::{DomainError, ErrorCode, render_json};
use eawf_model::keys::{MilestoneKey, ProjectCode};
use eawf_model::plan::{
    AcceptanceStyle, Appetite, CriterionEvidenceKind, CriterionGrounding, CriterionSpec,
    EffortBucket, MilestoneCreateSpec, OwnerPrincipal, PlanBody, PlanRevisionProposal,
    PlannedBatch, PlannedGate, PlannedTask, PrincipalKind, QualityDimension, RunPurpose,
    SubmitPlanParams, TaskPriority,
};
use eawf_model::question::{AskedBy, Bulk, QuestionSet};
use eawf_model::schema;
use eawf_model::urn::{EntityKey, Urn, UrnTarget};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::cli::{print_envelope, print_text};
use crate::hub_call;
use crate::usage::{Failure, UsageError};
use crate::verbs::Invocation;

/// The flags every payload verb takes.
#[derive(Debug, clap::Args)]
pub struct PayloadArgs {
    /// The payload file holding the request.
    #[arg(long, value_name = "SPEC")]
    pub from_spec: Option<PathBuf>,
    /// Print one minimal valid payload document and send nothing.
    #[arg(long)]
    pub example: bool,
    /// Validate the payload file against the request schema and write nothing.
    #[arg(long)]
    pub check: bool,
}

/// The request type a payload verb reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Payload {
    /// The request of `eawf plan submit`.
    SubmitPlanParams,
    /// The request of `eawf ask`.
    QuestionSet,
}

impl Payload {
    /// Returns the name of the request type, the name of its schema.
    #[must_use]
    pub const fn type_name(self) -> &'static str {
        match self {
            Self::SubmitPlanParams => "SubmitPlanParams",
            Self::QuestionSet => "QuestionSet",
        }
    }
}

/// Prints the example document of `payload` on stdout.
///
/// # Errors
///
/// Returns a defect when the example's constant keys do not parse or the
/// document does not serialize.
pub fn print_example(payload: Payload) -> Result<(), Failure> {
    let text = match payload {
        Payload::SubmitPlanParams => render_json(&submit_plan_params()?),
        Payload::QuestionSet => render_json(&question_set()?),
    }
    .map_err(defect)?;
    print_text(&format!("{text}\n"));
    Ok(())
}

fn defect(error: impl Display) -> Failure {
    Failure::Defect(format!("the example payload does not build: {error}"))
}

fn parse<T: FromStr>(text: &str) -> Result<T, Failure>
where
    T::Err: Display,
{
    text.parse().map_err(defect)
}

/// Returns the URN of `key` in the sample project `ABC`.
fn entity(key: EntityKey) -> Result<Urn, Failure> {
    let code: ProjectCode = parse("ABC")?;
    Urn::new(UrnTarget::Entity {
        workspace: code.clone(),
        project: code.clone(),
        repository: code,
        key,
    })
    .map_err(defect)
}

/// A proposal that creates one Milestone with one Batch of one Task, whose
/// criterion a gate proves.
fn submit_plan_params() -> Result<SubmitPlanParams, Failure> {
    let milestone: MilestoneKey = parse("MLS-0001")?;
    let batch = entity(EntityKey::Batch(parse("BAT-0001")?))?;
    let planner = "ABC-PLANNER".to_owned();
    Ok(SubmitPlanParams {
        // The command line puts its own working directory here when it
        // sends the request.
        cwd: PathBuf::from("."),
        proposal: PlanRevisionProposal {
            key: parse("PRV-0001")?,
            author: OwnerPrincipal {
                principal_kind: PrincipalKind::Service,
                principal_id: planner.clone(),
            },
            body: PlanBody {
                milestone_urn: entity(EntityKey::Milestone(milestone.clone()))?,
                milestone: MilestoneCreateSpec {
                    key: milestone,
                    primary_track_ref: entity(EntityKey::Track(parse("TRK-CORE")?))?,
                    contributing_track_refs: Vec::new(),
                    title: "Ship the first release".to_owned(),
                    description: None,
                    outcome: "The first release is published.".to_owned(),
                    appetite: Appetite::Bucket(EffortBucket::S),
                    target_date: None,
                    exclusions: Vec::new(),
                    acceptance_journey: Vec::new(),
                    required_batch_refs: Vec::new(),
                },
                batches: vec![PlannedBatch {
                    urn: batch.clone(),
                    repository_ref: Urn::new(UrnTarget::Repository(parse("ABC")?))
                        .map_err(defect)?
                        .to_string(),
                    title: Some("Publish the release".to_owned()),
                }],
                tasks: vec![planned_task(batch)?],
                citations: Vec::new(),
                source_atoms: Vec::new(),
                dropped_atoms: Vec::new(),
                new_surfaces: Vec::new(),
                dropped_tasks: Vec::new(),
            },
            parent_key: None,
        },
        actor: planner,
        idempotency_key: "plan-submit-PRV-0001".to_owned(),
        dry_run: false,
    })
}

/// The Task of the example plan, in the Batch `batch`.
fn planned_task(batch: Urn) -> Result<PlannedTask, Failure> {
    let gate = "G-01".to_owned();
    let task = entity(EntityKey::Task(parse("ABC-0001")?))?;
    Ok(PlannedTask {
        urn: task.to_string().try_into().map_err(defect)?,
        batch_ref: batch,
        priority: TaskPriority::P1,
        intent: "Write the release notes, so that a reader sees what changed.".to_owned(),
        criteria: vec![CriterionSpec {
            id: "c1".to_owned(),
            text: "The release notes name every change.".to_owned(),
            kind: "behavioral".to_owned(),
            acceptance_style: AcceptanceStyle::Binary,
            evidence_kind: CriterionEvidenceKind::Deterministic,
            gate_ids: vec![gate.clone()],
            required: true,
            waiver_reason: None,
            quality_dimension: QualityDimension::FunctionalSuitability,
            measurable_signal: "just test exits 0".to_owned(),
            response: None,
            oracle_tier: None,
            grounding: CriterionGrounding::default(),
            contract_refs: Vec::new(),
            accepted_risk_decision_ref: None,
        }],
        depends_on: Vec::new(),
        write_claims: vec!["docs/release-notes.md".to_owned()],
        run_purpose: Some(RunPurpose::Implement),
        exclusive: false,
        title: Some("Write the release notes".to_owned()),
        description: None,
        role: None,
        effort: Some(EffortBucket::S),
        kind: None,
        gates: vec![PlannedGate {
            id: gate,
            argv: vec!["just".to_owned(), "test".to_owned()],
        }],
    })
}

/// A set of one question about a Milestone.
fn question_set() -> Result<QuestionSet, Failure> {
    Ok(QuestionSet {
        key: parse("QSET-0001")?,
        revision: NonZeroU32::MIN,
        title: "Choose the release channel".to_owned(),
        intro: None,
        scope_ref: entity(EntityKey::Milestone(parse("MLS-0001")?))?,
        asked_by: AskedBy {
            principal: "agent".to_owned(),
            run: None,
        },
        questions: vec![parse("ACT-0001")?],
        bulk: Bulk {
            all_recommended: false,
        },
    })
}

/// The remediation of every schema violation.
const FIX_FIELD: &str = "correct the field entity_ref names and run --check again";

/// Returns the payload file `--from-spec` names, for a verb that needs
/// one.
///
/// # Errors
///
/// Returns a usage error naming `--from-spec` when it is absent.
pub fn from_spec<'a>(invocation: &Invocation, args: &'a PayloadArgs) -> Result<&'a Path, Failure> {
    args.from_spec.as_deref().ok_or_else(|| {
        UsageError {
            message: format!("eawf {} needs a payload file", invocation.verb),
            entity_ref: Some("--from-spec".to_owned()),
            remediation: format!(
                "pass --from-spec <SPEC>, or print one with eawf {} --example",
                invocation.verb
            ),
        }
        .into()
    })
}

/// Reads the payload file `path` as the request type of `payload`: the
/// file must parse as JSON, meet the request schema and then read as the
/// type.
///
/// # Errors
///
/// Returns every refusal, each with code `schema_validation_failed` and
/// its field path in `entity_ref` (`$` for the document): one per schema
/// violation, else the one of an unreadable file, of text that is not
/// JSON, or of a value the type refuses after the schema passed it.
pub fn read<T: DeserializeOwned>(payload: Payload, path: &Path) -> Result<T, Vec<DomainError>> {
    let text = fs::read_to_string(path).map_err(|error| {
        vec![violation(
            "--from-spec",
            &format!("cannot read {}: {error}", path.display()),
        )]
    })?;
    let document: Value = serde_json::from_str(&text)
        .map_err(|error| vec![violation("", &format!("is not JSON: {error}"))])?;
    let schema = schema::schemas()
        .remove(payload.type_name())
        .map(|schema| schema.as_value().clone())
        .ok_or_else(|| vec![violation("", "has no request schema")])?;
    let found = violations(&schema, &document);
    if !found.is_empty() {
        return Err(found);
    }
    serde_json::from_value(document).map_err(|error| {
        vec![violation(
            "",
            &format!("is not a valid {}: {error}", payload.type_name()),
        )]
    })
}

/// Runs `--check` of a payload verb whose check sends nothing: prints
/// that the file is valid, or its refusals with exit 2.
///
/// # Errors
///
/// Returns the usage error of a missing `--from-spec`, and
/// [`Failure::Exit`] once the refusals are printed.
pub fn check<T: DeserializeOwned>(
    invocation: &Invocation,
    payload: Payload,
    args: &PayloadArgs,
) -> Result<(), Failure> {
    let path = from_spec(invocation, args)?;
    read::<T>(payload, path).map_err(|errors| hub_call::refuse(invocation, errors))?;
    if invocation.json {
        print_envelope(
            &invocation.verb,
            json!({ "type": payload.type_name(), "valid": true }),
        )
    } else {
        print_text(&format!(
            "{} is a valid {}\n",
            path.display(),
            payload.type_name()
        ));
        Ok(())
    }
}

/// Returns the refusal of the field at `path`.
fn violation(path: &str, problem: &str) -> DomainError {
    let field = if path.is_empty() { "$" } else { path };
    DomainError {
        code: ErrorCode::SchemaValidationFailed,
        message: format!("{field}: {problem}"),
        entity_ref: Some(field.to_owned()),
        guard: None,
        remediation: FIX_FIELD.to_owned(),
    }
}

/// Returns every violation of `document` against the root schema `root`,
/// in document order.
fn violations(root: &Value, document: &Value) -> Vec<DomainError> {
    let mut found = Vec::new();
    walk(root, root, document, "", &mut found);
    found
}

/// Returns the subschema a local reference `#/$defs/<name>` names.
fn resolve<'a>(root: &'a Value, reference: &str) -> Option<&'a Value> {
    let name = reference.strip_prefix("#/$defs/")?;
    root.get("$defs")?.get(name)
}

/// Returns the JSON kind of `value` as a schema `type` names it.
fn kind(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(number) if number.is_i64() || number.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Whether `value` is of the schema type `name`; an integer is a number.
fn is_type(name: &str, value: &Value) -> bool {
    let found = kind(value);
    name == found || (name == "number" && found == "integer")
}

/// Returns the type names a `type` keyword allows.
fn type_names(types: &Value) -> Vec<&str> {
    match types {
        Value::String(name) => vec![name.as_str()],
        Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => Vec::new(),
    }
}

/// Follows the `$ref` chain of `schema` to the schema that holds its own
/// keywords.
fn target<'a>(root: &'a Value, schema: &'a Value) -> &'a Value {
    let mut current = schema;
    // A chain longer than the definitions cannot be acyclic.
    let limit = root
        .get("$defs")
        .and_then(Value::as_object)
        .map_or(0, Map::len);
    for _ in 0..=limit {
        match current.get("$ref").and_then(Value::as_str) {
            Some(reference) => match resolve(root, reference) {
                Some(next) => current = next,
                None => break,
            },
            None => break,
        }
    }
    current
}

/// Whether the top-level `type` of `schema` admits the kind of `value`.
fn admits_kind(root: &Value, schema: &Value, value: &Value) -> bool {
    target(root, schema)
        .get("type")
        .is_none_or(|types| type_names(types).iter().any(|name| is_type(name, value)))
}

/// Adds the violations of `value` at `path` against `schema` to `found`.
fn walk(root: &Value, schema: &Value, value: &Value, path: &str, found: &mut Vec<DomainError>) {
    let Some(rules) = schema.as_object() else {
        return;
    };
    if let Some(reference) = rules.get("$ref").and_then(Value::as_str) {
        match resolve(root, reference) {
            Some(referenced) => walk(root, referenced, value, path, found),
            None => found.push(violation(
                path,
                &format!("its schema reference {reference} does not resolve"),
            )),
        }
    }
    if let Some(types) = rules.get("type") {
        let names = type_names(types);
        if !names.iter().any(|name| is_type(name, value)) {
            found.push(violation(
                path,
                &format!("is {}, not {}", kind(value), names.join(" or ")),
            ));
            return;
        }
    }
    if let Some(constant) = rules.get("const")
        && constant != value
    {
        found.push(violation(path, &format!("must be {constant}")));
    }
    if let Some(Value::Array(values)) = rules.get("enum")
        && !values.contains(value)
    {
        let listed: Vec<String> = values.iter().map(ToString::to_string).collect();
        found.push(violation(
            path,
            &format!("must be one of {}", listed.join(", ")),
        ));
    }
    for (keyword, exactly_one) in [("anyOf", false), ("oneOf", true)] {
        if let Some(Value::Array(branches)) = rules.get(keyword) {
            branch(root, branches, exactly_one, value, path, found);
        }
    }
    if let Value::Number(number) = value {
        bounds(rules, number, path, found);
    }
    if let Value::Object(fields) = value {
        object(root, rules, fields, path, found);
    }
    if let (Value::Array(items), Some(item_schema)) = (value, rules.get("items")) {
        for (index, item) in items.iter().enumerate() {
            walk(root, item_schema, item, &format!("{path}[{index}]"), found);
        }
    }
}

/// Checks `value` against the branches of `anyOf` (`exactly_one` false)
/// or `oneOf`. When no branch matches and only one admits the value's
/// kind, that branch's violations are reported, so a nested field keeps
/// its path; otherwise one violation names the allowed values or shapes.
fn branch(
    root: &Value,
    branches: &[Value],
    exactly_one: bool,
    value: &Value,
    path: &str,
    found: &mut Vec<DomainError>,
) {
    let outcomes: Vec<Vec<DomainError>> = branches
        .iter()
        .map(|branch| {
            let mut inner = Vec::new();
            walk(root, branch, value, path, &mut inner);
            inner
        })
        .collect();
    let matched = outcomes.iter().filter(|inner| inner.is_empty()).count();
    if matched == 1 || (matched > 1 && !exactly_one) {
        return;
    }
    if matched > 1 {
        found.push(violation(
            path,
            &format!("matches {matched} shapes, and exactly one is allowed"),
        ));
        return;
    }
    let admitting: Vec<usize> = branches
        .iter()
        .enumerate()
        .filter(|(_, branch)| admits_kind(root, branch, value))
        .map(|(index, _)| index)
        .collect();
    if let [only] = admitting.as_slice() {
        found.extend(outcomes.into_iter().nth(*only).into_iter().flatten());
        return;
    }
    let constants: Option<Vec<String>> = branches
        .iter()
        .map(|branch| target(root, branch).get("const").map(ToString::to_string))
        .collect();
    let problem = constants.map_or_else(
        || "matches none of the allowed shapes".to_owned(),
        |constants| format!("must be one of {}", constants.join(", ")),
    );
    found.push(violation(path, &problem));
}

/// Checks a number against `minimum`, `maximum` and an integer `format`.
fn bounds(
    rules: &Map<String, Value>,
    number: &serde_json::Number,
    path: &str,
    found: &mut Vec<DomainError>,
) {
    let Some(value) = number.as_f64() else {
        return;
    };
    let range = match rules.get("format").and_then(Value::as_str) {
        Some("uint8") => Some((0.0, f64::from(u8::MAX))),
        Some("uint32") => Some((0.0, f64::from(u32::MAX))),
        Some("int32") => Some((f64::from(i32::MIN), f64::from(i32::MAX))),
        // u64::MAX is not exact as a float; a value past it fails the
        // integer read that follows the schema.
        Some("uint64" | "uint") => Some((0.0, f64::MAX)),
        Some(_) | None => None,
    };
    let minimum = rules.get("minimum").and_then(Value::as_f64);
    let maximum = rules.get("maximum").and_then(Value::as_f64);
    let low = [minimum, range.map(|(low, _)| low)]
        .into_iter()
        .flatten()
        .reduce(f64::max);
    let high = [maximum, range.map(|(_, high)| high)]
        .into_iter()
        .flatten()
        .reduce(f64::min);
    if let Some(low) = low
        && value < low
    {
        found.push(violation(
            path,
            &format!("is {number}, below the minimum {low}"),
        ));
    }
    if let Some(high) = high
        && value > high
    {
        found.push(violation(
            path,
            &format!("is {number}, above the maximum {high}"),
        ));
    }
}

/// Checks an object's fields: each required one present, each named one
/// against its schema, and each other one against `additionalProperties`.
fn object(
    root: &Value,
    rules: &Map<String, Value>,
    fields: &Map<String, Value>,
    path: &str,
    found: &mut Vec<DomainError>,
) {
    let child = |name: &str| {
        if path.is_empty() {
            name.to_owned()
        } else {
            format!("{path}.{name}")
        }
    };
    let properties = rules.get("properties").and_then(Value::as_object);
    if let Some(Value::Array(required)) = rules.get("required") {
        for name in required.iter().filter_map(Value::as_str) {
            if !fields.contains_key(name) {
                found.push(violation(&child(name), "is required"));
            }
        }
    }
    for (name, field) in fields {
        match properties.and_then(|properties| properties.get(name)) {
            Some(field_schema) => walk(root, field_schema, field, &child(name), found),
            None => match rules.get("additionalProperties") {
                Some(Value::Bool(false)) => {
                    found.push(violation(&child(name), "is not a field of this object"));
                }
                Some(extra) => walk(root, extra, field, &child(name), found),
                None => {}
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use eawf_model::error::ErrorCode;
    use eawf_model::plan::SubmitPlanParams;
    use eawf_model::question::QuestionSet;
    use eawf_model::schema;
    use serde_json::{Value, json};

    use super::{Payload, question_set, read, submit_plan_params, violations};

    /// The schema keywords `violations` reads; every other keyword of a
    /// request schema must be one of [`ANNOTATIONS`].
    const KEYWORDS: [&str; 13] = [
        "$ref",
        "additionalProperties",
        "anyOf",
        "const",
        "enum",
        "format",
        "items",
        "maximum",
        "minimum",
        "oneOf",
        "properties",
        "required",
        "type",
    ];

    /// The schema keywords that constrain nothing.
    const ANNOTATIONS: [&str; 5] = ["$defs", "$schema", "default", "description", "title"];

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn schema_of(payload: Payload) -> Result<Value, Box<dyn std::error::Error>> {
        Ok(schema::schemas()
            .remove(payload.type_name())
            .ok_or("no schema")?
            .as_value()
            .clone())
    }

    fn refs(found: &[eawf_model::error::DomainError]) -> Vec<&str> {
        found
            .iter()
            .filter_map(|error| error.entity_ref.as_deref())
            .collect()
    }

    /// Adds every keyword of `schema` to `seen`, stepping over the names
    /// under `properties` and `$defs`, which are not keywords.
    fn keywords(schema: &Value, seen: &mut BTreeSet<String>) {
        match schema {
            Value::Object(rules) => {
                for (keyword, inner) in rules {
                    seen.insert(keyword.clone());
                    match (keyword.as_str(), inner) {
                        ("properties" | "$defs", Value::Object(named)) => {
                            named.values().for_each(|value| keywords(value, seen));
                        }
                        ("const" | "default" | "enum" | "required", _) => {}
                        _ => keywords(inner, seen),
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|item| keywords(item, seen)),
            Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) => {}
        }
    }

    #[test]
    fn payload_check_reads_every_keyword_of_the_request_schemas() -> TestResult {
        let known: BTreeSet<&str> = KEYWORDS.iter().chain(&ANNOTATIONS).copied().collect();
        for payload in [Payload::SubmitPlanParams, Payload::QuestionSet] {
            let mut seen = BTreeSet::new();
            keywords(&schema_of(payload)?, &mut seen);
            let unknown: Vec<&String> = seen
                .iter()
                .filter(|word| !known.contains(word.as_str()))
                .collect();
            assert!(unknown.is_empty(), "{}: {unknown:?}", payload.type_name());
        }
        Ok(())
    }

    #[test]
    fn payload_check_accepts_each_example() -> TestResult {
        let plan = serde_json::to_value(submit_plan_params().map_err(|_| "example")?)?;
        assert!(violations(&schema_of(Payload::SubmitPlanParams)?, &plan).is_empty());
        let set = serde_json::to_value(question_set().map_err(|_| "example")?)?;
        assert!(violations(&schema_of(Payload::QuestionSet)?, &set).is_empty());
        Ok(())
    }

    #[test]
    fn payload_check_lists_every_violation_with_its_path() -> TestResult {
        let mut plan = serde_json::to_value(submit_plan_params().map_err(|_| "example")?)?;
        plan["dry_run"] = json!("yes");
        plan["proposal"]["body"]["milestone"]["extra"] = json!(1);
        if let Some(fields) = plan["proposal"]["author"].as_object_mut() {
            fields.remove("principal_id");
        }
        plan["proposal"]["author"]["principal_kind"] = json!("robot");
        plan["proposal"]["body"]["tasks"] = json!([7]);
        let found = violations(&schema_of(Payload::SubmitPlanParams)?, &plan);
        assert_eq!(
            refs(&found),
            [
                "dry_run",
                "proposal.author.principal_id",
                "proposal.author.principal_kind",
                "proposal.body.milestone.extra",
                "proposal.body.tasks[0]",
            ]
        );
        assert!(
            found
                .iter()
                .all(|error| error.code == ErrorCode::SchemaValidationFailed)
        );
        assert!(
            found[2]
                .message
                .starts_with("proposal.author.principal_kind: must be one of ")
        );
        Ok(())
    }

    #[test]
    fn payload_check_refuses_the_document_at_its_root() -> TestResult {
        let schema = schema_of(Payload::QuestionSet)?;
        for document in [json!([]), json!(null), json!("set")] {
            assert_eq!(refs(&violations(&schema, &document)), ["$"], "{document}");
        }
        let empty = violations(&schema, &json!({}));
        assert_eq!(empty.len(), 7, "every required field of QuestionSet");
        Ok(())
    }

    #[test]
    fn payload_check_reports_a_nullable_field_inside_its_branch() -> TestResult {
        let mut set = serde_json::to_value(question_set().map_err(|_| "example")?)?;
        set["asked_by"]["run"] = json!(5);
        set["revision"] = json!(0);
        let found = violations(&schema_of(Payload::QuestionSet)?, &set);
        assert_eq!(refs(&found), ["asked_by.run", "revision"]);
        set["revision"] = json!(u64::from(u32::MAX) + 1);
        set["asked_by"]["run"] = json!(null);
        assert_eq!(
            refs(&violations(&schema_of(Payload::QuestionSet)?, &set)),
            ["revision"]
        );
        Ok(())
    }

    #[test]
    fn payload_check_read_refuses_a_missing_file_bad_json_and_a_bad_key() -> TestResult {
        let dir = tempfile::tempdir()?;
        let missing = read::<QuestionSet>(Payload::QuestionSet, &dir.path().join("none.json"));
        assert_eq!(
            missing.map(|_| ()).map_err(|e| refs(&e).join(",")),
            Err("--from-spec".to_owned())
        );
        let file = dir.path().join("set.json");
        std::fs::write(&file, "{")?;
        let bad = read::<QuestionSet>(Payload::QuestionSet, &file);
        assert_eq!(
            bad.map(|_| ()).map_err(|e| refs(&e).join(",")),
            Err("$".to_owned())
        );
        let mut plan = serde_json::to_value(submit_plan_params().map_err(|_| "example")?)?;
        plan["proposal"]["key"] = json!("PRV-1");
        std::fs::write(&file, plan.to_string())?;
        let refused = read::<SubmitPlanParams>(Payload::SubmitPlanParams, &file)
            .map(|_| ())
            .map_err(|errors| errors.len());
        assert_eq!(
            refused,
            Err(1),
            "the schema passes it and the key grammar refuses it"
        );
        plan["proposal"]["key"] = json!("PRV-0001");
        std::fs::write(&file, plan.to_string())?;
        assert!(read::<SubmitPlanParams>(Payload::SubmitPlanParams, &file).is_ok());
        Ok(())
    }
}
