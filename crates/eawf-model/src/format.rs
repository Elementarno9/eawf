//! The store format this binary writes and the oldest it reads, and the
//! `format.lock` record that ties the schemas of the stored rows to the
//! format they belong to. Every row refuses a field it does not declare, so
//! adding a field, even an optional one, is a format change: a reader of the
//! old format would refuse the new row.

use std::collections::BTreeMap;

use schemars::Schema;
use schemars::transform::{RecursiveTransform, Transform};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::schema::render;

/// The format every record this binary writes carries.
pub const FORMAT_WRITE: u32 = 2;

/// The oldest format this binary reads; format 1 is the 0.7.x layout, which
/// only the importer reads.
pub const FORMAT_READ_MIN: u32 = 2;

/// The schema names of the row types whose schemas `format.lock` hashes.
pub const ROW_TYPES: [&str; 6] = [
    "BatchRow",
    "CriterionEvidence",
    "MilestoneRow",
    "PlanRevisionRow",
    "TaskRow",
    "TrackRow",
];

/// The content of `crates/eawf-model/format.lock`: the format the row
/// schemas belong to and the digest of those schemas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormatLock {
    /// The store format the hashed row schemas belong to.
    pub format: u32,
    /// The lowercase hex SHA-256 of the row schemas, as
    /// [`row_schema_sha256`] computes it.
    pub schema_sha256: String,
}

/// Returns the lowercase hex SHA-256 over the row types of `schemas`, in
/// name order: for each, its name, a newline and its rendered schema with
/// every `description` removed. Entries of `schemas` that are not row
/// types are left out. Descriptions come from doc comments and change no
/// stored row, so editing one is no format change.
#[must_use]
pub fn row_schema_sha256(schemas: &BTreeMap<&str, Schema>) -> String {
    let mut strip = RecursiveTransform(|schema: &mut Schema| {
        schema.remove("description");
    });
    let mut hasher = Sha256::new();
    for (name, schema) in schemas.iter().filter(|(name, _)| ROW_TYPES.contains(name)) {
        let mut shape = schema.clone();
        strip.transform(&mut shape);
        hasher.update(name.as_bytes());
        hasher.update(b"\n");
        hasher.update(render(&shape).as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}
