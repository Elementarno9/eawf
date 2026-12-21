//! The field comparison of spec 10 item 4: both records normalised, every
//! path whose value changed or that one side lacks listed as a difference,
//! each difference classed by the rules that cover it, and the exchange
//! classed by its differences.

use serde_json::Value;

use super::corpus::Exchange;
use super::mapping::{self, Mapped, Rules};
use super::normalise::{normalise, untemplate};
use super::report::{Change, Difference, DifferenceClass, ExchangeClass, ExchangeReport, Report};

/// The JSON-RPC code of a method the answering side does not know.
const METHOD_NOT_FOUND: i64 = -32_601;

/// The path of a JSON-RPC error answer.
const ERROR: &str = "rpc.response.error";

/// The 0.7.4 record as the Rust side is expected to answer it: N8 applied,
/// then the exchange's mapping entry.
///
/// # Returns
///
/// The mapped record with the Rust operation and the rules applied.
pub fn expect(baseline: &Value, rules: &Rules, kind: Option<&str>) -> Mapped {
    mapping::apply(&untemplate(baseline), rules, kind)
}

/// Compares the recorded `baseline` of one exchange with `other`, a second
/// recording or a replay of it.
///
/// # Returns
///
/// The exchange's report: `not_served` when `other` answers -32601, the
/// baseline did not and no rule or row covers the added error, otherwise
/// its differences, each `intended` when a rule or row covers it and
/// `unexplained` when none does, and the class they give the exchange.
pub fn exchange(exchange: &Exchange, other: &Value, rules: &Rules) -> ExchangeReport {
    let row = &exchange.row;
    let expected = expect(&exchange.record, rules, row.kind.as_deref());
    let code = |record: &Value| {
        record
            .pointer("/rpc/response/error/code")
            .and_then(Value::as_i64)
    };
    let mut report = ExchangeReport {
        exchange: row.exchange.clone(),
        operation: row.operation.clone(),
        rust_operation: expected.rust_operation.clone(),
        class: ExchangeClass::NotServed,
        mapped: Vec::new(),
        differences: Vec::new(),
    };
    let ruled_unbuilt = rules
        .cover(
            &expected.declared,
            &row.exchange,
            &row.operation,
            ERROR,
            Change::Added,
        )
        .is_some();
    if code(other) == Some(METHOD_NOT_FOUND)
        && code(&exchange.record) != Some(METHOD_NOT_FOUND)
        && !ruled_unbuilt
    {
        return report;
    }
    let mut differences = Vec::new();
    diff(
        &normalise(&expected.record),
        &normalise(&untemplate(other)),
        "",
        &mut differences,
    );
    for difference in &mut differences {
        let cover = rules.cover(
            &expected.declared,
            &row.exchange,
            &row.operation,
            &difference.path,
            difference.change,
        );
        difference.class = if cover.is_some() {
            DifferenceClass::Intended
        } else {
            DifferenceClass::Unexplained
        };
        difference.reference = cover;
    }
    report.class = class_of(&differences);
    report.mapped = expected.declared;
    report.differences = differences;
    report
}

/// Compares two recordings of the same exchanges, as the normaliser
/// self-check does: every exchange of `baseline` against the one of
/// `second` with the same id.
///
/// # Returns
///
/// The report over `baseline`'s exchanges in index order; an exchange
/// `second` lacks is `not_served`.
pub fn recordings(baseline: &[Exchange], second: &[Exchange], rules: &Rules) -> Report {
    let rows = baseline
        .iter()
        .map(|recorded| {
            let other = second
                .iter()
                .find(|other| other.row.exchange == recorded.row.exchange);
            match other {
                Some(other) => exchange(recorded, &other.record, rules),
                None => ExchangeReport::not_served(recorded, rules),
            }
        })
        .collect();
    Report::new(rows)
}

/// The class of an exchange with `differences`.
fn class_of(differences: &[Difference]) -> ExchangeClass {
    if differences
        .iter()
        .any(|difference| difference.class == DifferenceClass::Unexplained)
    {
        ExchangeClass::Unexplained
    } else if differences.is_empty() {
        ExchangeClass::Equal
    } else {
        ExchangeClass::Intended
    }
}

/// Lists every path where `baseline` and `replay` differ. Objects are
/// compared key by key; lists of one length item by item; anything else,
/// lists of different lengths included, as one value.
pub fn diff(baseline: &Value, replay: &Value, path: &str, out: &mut Vec<Difference>) {
    match (baseline, replay) {
        (Value::Object(left), Value::Object(right)) => {
            let mut keys: Vec<&String> = left.keys().chain(right.keys()).collect();
            keys.sort();
            keys.dedup();
            for key in keys {
                let at = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match (left.get(key), right.get(key)) {
                    (Some(left), Some(right)) => diff(left, right, &at, out),
                    (Some(left), None) => out.push(Difference::new(
                        at,
                        Change::Missing,
                        Some(left.clone()),
                        None,
                    )),
                    (None, Some(right)) => out.push(Difference::new(
                        at,
                        Change::Added,
                        None,
                        Some(right.clone()),
                    )),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(left), Value::Array(right)) if left.len() == right.len() => {
            for (index, (left, right)) in left.iter().zip(right).enumerate() {
                diff(left, right, &format!("{path}[{index}]"), out);
            }
        }
        (left, right) if left != right => out.push(Difference::new(
            path.to_owned(),
            Change::Changed,
            Some(left.clone()),
            Some(right.clone()),
        )),
        _ => {}
    }
}
