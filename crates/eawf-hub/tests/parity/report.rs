//! The comparator report: each exchange with its class and differences,
//! the totals per exchange class and the count of unexplained differences
//! the parity trip condition reads.

use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::corpus::Exchange;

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
    /// The name the exchange is replayed through once a mapping entry
    /// applies; null while no mapping is applied.
    pub rust_operation: Option<String>,
    pub class: ExchangeClass,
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
    /// The hub has no answer for the operation yet; not a difference.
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
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Changed,
    Missing,
    Added,
}

/// Whether a rule covers a difference.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DifferenceClass {
    Intended,
    Unexplained,
}

impl Report {
    /// Classes every exchange `not_served`, because no hub answers yet.
    ///
    /// # Returns
    ///
    /// A report with one `not_served` entry per exchange, in corpus order,
    /// and no difference.
    pub fn not_served(exchanges: &[Exchange]) -> Self {
        let exchanges: Vec<ExchangeReport> = exchanges
            .iter()
            .map(|exchange| ExchangeReport {
                exchange: exchange.row.exchange.clone(),
                operation: exchange.row.operation.clone(),
                rust_operation: None,
                class: ExchangeClass::NotServed,
                differences: Vec::new(),
            })
            .collect();
        let totals = Totals {
            equal: 0,
            intended: 0,
            unexplained: 0,
            not_served: exchanges.len() as u64,
        };
        Self {
            exchanges,
            totals,
            unexplained_differences: 0,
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
