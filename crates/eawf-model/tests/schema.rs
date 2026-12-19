//! The schema dump: every object schema in it is closed, the checked-in
//! copy under `schemas/` matches a fresh dump, no source file flattens a
//! field, and `format.lock` matches the stored record schemas.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use eawf_model::format::{
    FORMAT_READ_MIN, FORMAT_WRITE, FormatLock, STORED_TYPES, WIRE_TYPES, row_schema_sha256,
};
use eawf_model::schema;
use schemars::{JsonSchema, Schema};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn checked_in() -> PathBuf {
    repo_root().join("schemas")
}

fn bless() -> bool {
    std::env::var_os("EAWF_BLESS").is_some_and(|value| value == "1")
}

/// A throwaway folder for one test, empty on return.
fn scratch(name: &str) -> io::Result<PathBuf> {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}-{}", std::process::id()));
    if dir.exists() {
        fs::remove_dir_all(&dir)?;
    }
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Reads every `.json` file of `dir`, keyed by file name.
fn read_dump(dir: &Path) -> io::Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            let name = entry.file_name().to_string_lossy().into_owned();
            files.insert(name, fs::read_to_string(&path)?);
        }
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// Closed objects.

/// The fire-proof request: a shared field group flattened into a request
/// instead of nested under a named field. serde does not support refusing
/// unknown fields on either side of a flatten, so neither struct does.
#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct FlattenedRequest {
    idempotency_key: String,
    #[serde(flatten)]
    target: Target,
}

#[derive(Debug, Serialize, Deserialize, JsonSchema)]
struct Target {
    key: String,
    expected_revision: u64,
}

#[test]
fn schema_objects_closed() {
    let dump = read_dump(&checked_in()).unwrap();
    // operations.json, the operation index, is the one file under schemas/
    // that is data rather than a schema.
    assert_eq!(
        dump.len(),
        schema::schemas().len() + 1,
        "schemas/ holds one file per dumped type and the operation index"
    );
    let mut open = Vec::new();
    for (name, text) in dump.iter().filter(|(name, _)| *name != "operations.json") {
        let value: Value = serde_json::from_str(text).unwrap();
        open.extend(
            schema::closed_objects(&value)
                .into_iter()
                .map(|pointer| format!("schemas/{name}{pointer}")),
        );
    }
    assert_eq!(open, Vec::<String>::new());

    let flattened = schemars::schema_for!(FlattenedRequest);
    assert_eq!(
        schema::closed_objects(flattened.as_value()),
        vec!["#".to_owned()],
        "the flattened request admits unknown keys: {flattened:?}"
    );
}

#[test]
fn schema_objects_closed_reports_only_objects_that_admit_unknown_keys() {
    let value = json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "struct_open": {"type": "object", "properties": {"a": {"type": "string"}}},
            "struct_true": {"properties": {"a": true}, "additionalProperties": true},
            "struct_with_map": {
                "type": "object",
                "properties": {"a": true},
                "additionalProperties": {"type": "string"}
            },
            "bare": {"type": ["object", "null"]},
            "typed_map": {"type": "object", "additionalProperties": {"type": "string"}},
            "any_map": {"type": "object", "additionalProperties": true},
            "map_of_open": {
                "type": "object",
                "additionalProperties": {"type": "object", "properties": {"b": true}}
            },
            "properties": {"type": "string", "enum": [{"type": "object"}]},
            "list": {"type": "array", "items": {"type": "object"}}
        },
        "anyOf": [{"type": "object", "properties": {"c": true}, "additionalProperties": false}],
        "$defs": {"a/b~c": {"type": "object"}},
        "default": {"type": "object"}
    });
    assert_eq!(
        schema::closed_objects(&value),
        vec![
            "#/$defs/a~1b~0c".to_owned(),
            "#/properties/bare".to_owned(),
            "#/properties/list/items".to_owned(),
            "#/properties/map_of_open/additionalProperties".to_owned(),
            "#/properties/struct_open".to_owned(),
            "#/properties/struct_true".to_owned(),
            "#/properties/struct_with_map".to_owned(),
        ]
    );
    assert_eq!(schema::closed_objects(&json!(true)), Vec::<String>::new());
    assert_eq!(schema::closed_objects(&json!({})), Vec::<String>::new());
    assert_eq!(
        schema::closed_objects(&json!({"type": "object"})),
        vec!["#".to_owned()]
    );
}

// ---------------------------------------------------------------------------
// Drift against the checked-in dump.

/// Names `schemas/<file>` for every file that only one side holds or that
/// differs between them.
fn dump_differences(
    checked_in: &BTreeMap<String, String>,
    generated: &BTreeMap<String, String>,
) -> Vec<String> {
    let mut names: Vec<&String> = checked_in.keys().chain(generated.keys()).collect();
    names.sort();
    names.dedup();
    names
        .into_iter()
        .filter(|name| checked_in.get(*name) != generated.get(*name))
        .map(|name| format!("schemas/{name}"))
        .collect()
}

#[test]
fn schema_dump_up_to_date() {
    let generated_dir = scratch("schema-dump").unwrap();
    schema::dump(&generated_dir).unwrap();
    let generated = read_dump(&generated_dir).unwrap();
    fs::remove_dir_all(&generated_dir).unwrap();
    // One file per schema, plus operations.json, the operation index.
    assert_eq!(generated.len(), schema::schemas().len() + 1);

    if bless() {
        let target = checked_in();
        if target.is_dir() {
            for name in read_dump(&target).unwrap().keys() {
                fs::remove_file(target.join(name)).unwrap();
            }
        }
        schema::dump(&target).unwrap();
    }
    let checked = read_dump(&checked_in()).unwrap();
    assert_eq!(
        dump_differences(&checked, &generated),
        Vec::<String>::new(),
        "schemas/ differs from the dump; run the test with EAWF_BLESS=1"
    );

    let mut renamed = checked;
    let params = renamed.get_mut("JobStartParams.json").unwrap();
    assert!(params.contains("\"skill\": {"), "{params}");
    *params = params.replace("\"skill\": {", "\"skill_name\": {");
    assert_eq!(
        dump_differences(&renamed, &generated),
        vec!["schemas/JobStartParams.json".to_owned()]
    );
}

// ---------------------------------------------------------------------------
// No flattened field in source.

/// Collects every `.rs` file under `dir`, recursively, leaving out fixture
/// trees (`tests/fixtures/`), which hold data rather than compiled code.
fn rust_files(dir: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            let fixtures = path.ends_with("tests/fixtures");
            if !fixtures {
                rust_files(&path, files)?;
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            files.push(path);
        }
    }
    Ok(())
}

/// Whether `text` holds a serde attribute that lists `flatten`, alone or
/// among other arguments.
fn holds_flatten(text: &str) -> bool {
    text.match_indices("serde(").any(|(at, needle)| {
        let arguments = text[at + needle.len()..].split(')').next().unwrap_or("");
        arguments
            .split(',')
            .any(|argument| argument.trim() == "flatten")
    })
}

/// Returns the path, relative to `root`, of every `.rs` file under
/// `<root>/crates/` that flattens a field.
fn flatten_sites(root: &Path) -> io::Result<Vec<String>> {
    let mut files = Vec::new();
    rust_files(&root.join("crates"), &mut files)?;
    files.sort();
    let mut sites = Vec::new();
    for file in files {
        if holds_flatten(&fs::read_to_string(&file)?) {
            let relative = file.strip_prefix(root).unwrap_or(&file);
            sites.push(relative.to_string_lossy().replace('\\', "/"));
        }
    }
    Ok(sites)
}

#[test]
fn schema_no_flatten_in_source() {
    assert_eq!(
        flatten_sites(&repo_root()).unwrap(),
        vec!["crates/eawf-model/tests/schema.rs".to_owned()],
        "only the fire-proof request of this file may flatten a field"
    );
}

#[test]
fn schema_no_flatten_in_source_reports_a_flattened_field() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/flatten-scan");
    assert_eq!(
        flatten_sites(&fixture).unwrap(),
        vec![
            "crates/eawf-demo/src/lib.rs".to_owned(),
            "crates/eawf-demo/src/listed.rs".to_owned(),
        ]
    );
}

// ---------------------------------------------------------------------------
// format.lock.

/// Why `format.lock` does not match the stored record schemas.
#[derive(Debug, PartialEq, Eq)]
enum LockMismatch {
    /// The lock names another format than the binary writes.
    Format { locked: u32 },
    /// The stored record schemas changed while the format stayed.
    Schemas { locked: String, computed: String },
}

fn lock_mismatch(lock: &FormatLock, schemas: &BTreeMap<&str, Schema>) -> Option<LockMismatch> {
    let computed = row_schema_sha256(schemas);
    if lock.format != FORMAT_WRITE {
        Some(LockMismatch::Format {
            locked: lock.format,
        })
    } else if lock.schema_sha256 != computed {
        Some(LockMismatch::Schemas {
            locked: lock.schema_sha256.clone(),
            computed,
        })
    } else {
        None
    }
}

#[test]
fn format_lock_matches() {
    assert_eq!(FORMAT_WRITE, 2);
    assert_eq!(FORMAT_READ_MIN, 2);
    let text =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("format.lock")).unwrap();
    let lock: FormatLock = serde_json::from_str(&text).unwrap();
    let schemas = schema::schemas();
    assert_eq!(
        lock_mismatch(&lock, &schemas),
        None,
        "a stored record schema changed: bump FORMAT_WRITE and record the new format and digest in format.lock"
    );

    let mut changed = schemas;
    let properties = changed
        .get_mut("TaskRow")
        .and_then(|task_row| task_row.get_mut("properties"))
        .and_then(Value::as_object_mut)
        .unwrap();
    assert!(properties.contains_key("write_claims"));
    properties.insert("note".to_owned(), json!({"type": ["string", "null"]}));
    assert!(matches!(
        lock_mismatch(&lock, &changed),
        Some(LockMismatch::Schemas { .. })
    ));
    assert_eq!(lock.format, 2);

    let stale = FormatLock {
        format: 1,
        schema_sha256: lock.schema_sha256.clone(),
    };
    assert_eq!(
        lock_mismatch(&stale, &schema::schemas()),
        Some(LockMismatch::Format { locked: 1 })
    );
}

#[test]
fn format_lock_matches_ignores_descriptions() {
    let schemas = schema::schemas();
    let mut redocumented = schemas.clone();
    let task_row = redocumented.get_mut("TaskRow").unwrap();
    task_row.insert("description".to_owned(), json!("Another doc comment."));
    let key = task_row
        .get_mut("properties")
        .and_then(|properties| properties.get_mut("key"))
        .and_then(Value::as_object_mut)
        .unwrap();
    key.insert(
        "description".to_owned(),
        json!("Another field doc comment."),
    );
    assert_eq!(
        row_schema_sha256(&redocumented),
        row_schema_sha256(&schemas)
    );

    let unrelated = BTreeMap::from([("JobStartParams", schemas["JobStartParams"].clone())]);
    assert_eq!(
        row_schema_sha256(&unrelated),
        row_schema_sha256(&BTreeMap::new())
    );
}

/// How a dumped or listed type fails to be classed as stored or wire.
#[derive(Debug, PartialEq, Eq)]
enum ClassGap {
    /// A dumped type in neither list.
    Unclassified(String),
    /// A type in both lists.
    Both(String),
    /// A listed type the dump does not hold.
    NotDumped(String),
}

/// Returns every gap between the dumped types of `schemas` and the stored
/// and wire lists, in name order.
fn class_gaps(schemas: &BTreeMap<&str, Schema>) -> Vec<ClassGap> {
    let mut names: Vec<&str> = schemas
        .keys()
        .copied()
        .chain(STORED_TYPES)
        .chain(WIRE_TYPES)
        .collect();
    names.sort_unstable();
    names.dedup();
    names
        .into_iter()
        .filter_map(|name| {
            let stored = STORED_TYPES.contains(&name);
            let wire = WIRE_TYPES.contains(&name);
            if !schemas.contains_key(name) {
                Some(ClassGap::NotDumped(name.to_owned()))
            } else if stored && wire {
                Some(ClassGap::Both(name.to_owned()))
            } else if !stored && !wire {
                Some(ClassGap::Unclassified(name.to_owned()))
            } else {
                None
            }
        })
        .collect()
}

/// Returns `schemas` with an optional `probe` property added to `name`, or
/// `None` when `name` is not dumped, has no root properties or already holds
/// `probe`.
fn with_optional_field<'a>(
    schemas: &BTreeMap<&'a str, Schema>,
    name: &str,
) -> Option<BTreeMap<&'a str, Schema>> {
    let mut changed = schemas.clone();
    let properties = changed
        .get_mut(name)
        .and_then(|schema| schema.get_mut("properties"))
        .and_then(Value::as_object_mut)?;
    if properties.contains_key("probe") {
        return None;
    }
    properties.insert("probe".to_owned(), json!({"type": ["string", "null"]}));
    Some(changed)
}

#[test]
fn format_lock_covers_every_row_type() {
    let schemas = schema::schemas();
    assert_eq!(
        class_gaps(&schemas),
        Vec::<ClassGap>::new(),
        "class every dumped type in STORED_TYPES or WIRE_TYPES, once"
    );

    let mut extra = schemas.clone();
    extra.insert("AuditRow", schemas["DecisionRow"].clone());
    extra.remove("JobRef");
    assert_eq!(
        class_gaps(&extra),
        vec![
            ClassGap::Unclassified("AuditRow".to_owned()),
            ClassGap::NotDumped("JobRef".to_owned()),
        ]
    );

    let text =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("format.lock")).unwrap();
    let lock: FormatLock = serde_json::from_str(&text).unwrap();
    assert_eq!(lock_mismatch(&lock, &schemas), None);
    for name in ["DecisionRow", "RunRecord"].into_iter().chain(STORED_TYPES) {
        assert!(
            matches!(
                lock_mismatch(&lock, &with_optional_field(&schemas, name).unwrap()),
                Some(LockMismatch::Schemas { .. })
            ),
            "an optional field added to {name} leaves the hash unchanged"
        );
    }
    assert_eq!(FORMAT_WRITE, 2);
    let mut stored_only = schemas.clone();
    stored_only.retain(|name, _| !WIRE_TYPES.contains(name));
    assert_eq!(
        row_schema_sha256(&stored_only),
        row_schema_sha256(&schemas),
        "a wire type is hashed"
    );
}
