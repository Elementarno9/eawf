//! The comparator report: each exchange with its class and differences,
//! the totals per exchange class and the count of unexplained differences
//! the parity trip condition reads.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::corpus::Exchange;
use super::mapping::{Declared, Rules};

/// One replay's report, as written to `report.json`.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub exchanges: Vec<ExchangeReport>,
    pub totals: Totals,
    /// Distinct pairs of exchange and path classed `unexplained`.
    pub unexplained_differences: u64,
}

/// The outcome of one exchange.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExchangeReport {
    pub exchange: String,
    /// The 0.7.4 name the exchange was recorded under.
    pub operation: String,
    /// The name the exchange is replayed through when a mapping entry
    /// names one; null otherwise.
    pub rust_operation: Option<String>,
    pub class: ExchangeClass,
    /// The rules of the mapping entry applied before the comparison;
    /// empty when no entry applied or the exchange was not compared.
    pub mapped: Vec<Declared>,
    pub differences: Vec<Difference>,
}

/// The class of an exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExchangeClass {
    /// No difference.
    Equal,
    /// Every difference intended.
    Intended,
    /// At least one difference unexplained.
    Unexplained,
    /// The hub does not answer the exchange: a CLI exchange, a mutating
    /// one, which a shadow refuses, or an operation the hub answers with
    /// -32601; not a difference.
    NotServed,
}

/// The number of exchanges in each class.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Totals {
    pub equal: u64,
    pub intended: u64,
    pub unexplained: u64,
    pub not_served: u64,
}

/// One path whose value changed between the recorded and the replayed
/// exchange, or that one side lacks.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Difference {
    pub path: String,
    pub change: Change,
    /// The recorded 0.7.4 value; absent when the replay added the path.
    pub baseline: Option<Value>,
    /// The replayed value; absent when the replay lacks the path.
    pub replay: Option<Value>,
    pub class: DifferenceClass,
    /// The spec row or Decision that designs an intended difference.
    #[serde(rename = "ref")]
    pub reference: Option<String>,
}

/// How a path differs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Changed,
    Missing,
    Added,
}

/// Whether a rule covers a difference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DifferenceClass {
    Intended,
    Unexplained,
}

impl Difference {
    /// A difference at `path` that no rule covers yet.
    pub const fn new(
        path: String,
        change: Change,
        baseline: Option<Value>,
        replay: Option<Value>,
    ) -> Self {
        Self {
            path,
            change,
            baseline,
            replay,
            class: DifferenceClass::Unexplained,
            reference: None,
        }
    }
}

impl ExchangeReport {
    /// The report of an exchange the hub does not answer, with the Rust
    /// name its mapping entry gives it.
    pub fn not_served(exchange: &Exchange, rules: &Rules) -> Self {
        Self {
            exchange: exchange.row.exchange.clone(),
            operation: exchange.row.operation.clone(),
            rust_operation: rules
                .mapping
                .get(&exchange.row.operation)
                .map(|entry| entry.rust_operation.clone()),
            class: ExchangeClass::NotServed,
            mapped: Vec::new(),
            differences: Vec::new(),
        }
    }
}

impl Report {
    /// Builds the report of `exchanges`, in the order given, with the
    /// totals and the count of unexplained differences they add up to.
    pub fn new(exchanges: Vec<ExchangeReport>) -> Self {
        let count = |class| {
            exchanges
                .iter()
                .filter(|exchange| exchange.class == class)
                .count() as u64
        };
        let totals = Totals {
            equal: count(ExchangeClass::Equal),
            intended: count(ExchangeClass::Intended),
            unexplained: count(ExchangeClass::Unexplained),
            not_served: count(ExchangeClass::NotServed),
        };
        let unexplained: BTreeSet<(&str, &str)> = exchanges
            .iter()
            .flat_map(|exchange| {
                exchange
                    .differences
                    .iter()
                    .filter(|difference| difference.class == DifferenceClass::Unexplained)
                    .map(|difference| (exchange.exchange.as_str(), difference.path.as_str()))
            })
            .collect();
        let unexplained_differences = unexplained.len() as u64;
        Self {
            exchanges,
            totals,
            unexplained_differences,
        }
    }

    /// Writes the report as pretty JSON to `path`, creating its folder.
    ///
    /// # Errors
    ///
    /// Returns the I/O error when the folder or the file cannot be written.
    pub fn write(&self, path: &Path) -> io::Result<()> {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        let mut bytes = serde_json::to_vec_pretty(self)?;
        bytes.push(b'\n');
        fs::write(path, bytes)
    }
}
