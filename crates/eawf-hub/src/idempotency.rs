//! Replay and conflict detection for requests carrying an idempotency key.
//!
//! The hub keeps no table of its own: each mutation record carries the
//! stamp of the request it answers, and the entity index files the
//! receipt under the stamp's key. So a replay survives a restart or an
//! idle drop, and a request that writes nothing, such as a dry run, leaves
//! no entry by construction.

use eawf_model::domain::Receipt;
use eawf_model::error::{DomainError, ErrorCode};
use eawf_store::record::RequestStamp;
use serde_json::Value;

use crate::index::{Index, RunsLoaded};
use crate::jsonrpc::RpcError;
use crate::registry::Refusal;

/// The longest idempotency key, in characters, as 0.7.4 bounds it.
pub const KEY_MAX: usize = 128;

/// The request field that selects the repository; a retry from another
/// folder of the same repository is the same request, so it is left out
/// of the digest.
const CWD_FIELD: &str = "cwd";

/// Stamps the request `params` of `operation`, whose idempotency key is
/// `key`: its digest covers every parameter but `cwd`.
///
/// # Errors
///
/// Returns [`RpcError::InvalidParams`] for an empty key or one longer than
/// [`KEY_MAX`] characters, and [`RpcError::Internal`] when the digest does
/// not form.
pub fn stamp(operation: &str, key: &str, params: &Value) -> Result<RequestStamp, RpcError> {
    if key.is_empty() || key.chars().count() > KEY_MAX {
        return Err(RpcError::InvalidParams(format!(
            "idempotency_key must be 1 to {KEY_MAX} characters"
        )));
    }
    let mut digested = params.clone();
    if let Some(fields) = digested.as_object_mut() {
        fields.remove(CWD_FIELD);
    }
    RequestStamp::new(operation, key, &digested)
        .map_err(|error| RpcError::Internal(error.to_string()))
}

/// Returns the receipt of the request `stamp` names when `index` already
/// committed it: a replay. `None` when no mutation used its key.
///
/// # Errors
///
/// Refuses with `idempotency_conflict` when a mutation committed under the
/// key answered another request: other params or another operation.
pub fn prior(
    index: &Index,
    stamp: &RequestStamp,
    runs: RunsLoaded,
) -> Result<Option<Receipt>, Refusal> {
    match index.answered(&stamp.idempotency_key, runs) {
        None => Ok(None),
        // The digest covers only the params, and two operations can share a
        // params shape, so the operation must match as well.
        Some((digest, receipt))
            if *digest == stamp.digest && receipt.operation == stamp.operation =>
        {
            Ok(Some(receipt.clone()))
        }
        Some((_, receipt)) => Err(Refusal::Domain(DomainError {
            code: ErrorCode::IdempotencyConflict,
            message: format!(
                "idempotency key {} was used for another {} request",
                stamp.idempotency_key, receipt.operation
            ),
            entity_ref: Some(receipt.entity_ref.clone()),
            guard: None,
            remediation: "send a new idempotency key for a new request".to_owned(),
        })),
    }
}

#[cfg(test)]
mod tests {
    use eawf_model::domain::AppendKind;
    use eawf_model::error::ErrorCode;
    use eawf_store::record::{Body, Payload, Record, RecordAppended, RequestStamp, UtcMillis};
    use serde_json::json;

    use super::{KEY_MAX, prior, stamp};
    use crate::index::Index;
    use crate::jsonrpc::RpcError;
    use crate::registry::Refusal;

    #[test]
    fn stamp_bounds_the_key_to_one_through_128_characters() {
        let params = json!({});
        assert!(matches!(
            stamp("op", "", &params),
            Err(RpcError::InvalidParams(_))
        ));
        assert!(stamp("op", "k", &params).is_ok());
        assert!(stamp("op", &"é".repeat(KEY_MAX), &params).is_ok());
        assert!(matches!(
            stamp("op", &"k".repeat(KEY_MAX + 1), &params),
            Err(RpcError::InvalidParams(_))
        ));
    }

    #[test]
    fn stamp_leaves_the_working_directory_out_of_the_digest() {
        let here = stamp("op", "k", &json!({"cwd": "/a", "x": 1})).unwrap();
        let there = stamp("op", "k", &json!({"cwd": "/b", "x": 1})).unwrap();
        let other = stamp("op", "k", &json!({"cwd": "/a", "x": 2})).unwrap();
        assert_eq!(here.digest, there.digest);
        assert_ne!(here.digest, other.digest);
    }

    fn appended(request: RequestStamp) -> Record {
        Record {
            seq: 3,
            prev: None,
            at: UtcMillis::try_from("2027-01-14T09:12:40.118Z".to_owned()).unwrap(),
            actor: "hub".to_owned(),
            repo: "ABC".parse().unwrap(),
            payload: Payload::Inline(Body::RecordAppended(RecordAppended {
                request,
                kind: AppendKind::Audit,
                record: json!({}),
            })),
        }
    }

    #[test]
    fn prior_replays_the_same_request_and_refuses_another_under_its_key() {
        let mut index = Index::default();
        let first = stamp("domain.record.append", "k", &json!({"x": 1})).unwrap();
        assert_eq!(
            prior(&index, &first, index.runs_loaded().unwrap()),
            Ok(None)
        );
        index.apply(&appended(first.clone()));

        let receipt = prior(&index, &first, index.runs_loaded().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(receipt.entity_ref, "audit@3");
        let other = stamp("domain.record.append", "k", &json!({"x": 2})).unwrap();
        assert!(matches!(
            prior(&index, &other, index.runs_loaded().unwrap()),
            Err(Refusal::Domain(error)) if error.code == ErrorCode::IdempotencyConflict
        ));
        let elsewhere = stamp("domain.evidence.record", "k", &json!({"x": 1})).unwrap();
        assert_eq!(elsewhere.digest, first.digest);
        assert!(matches!(
            prior(&index, &elsewhere, index.runs_loaded().unwrap()),
            Err(Refusal::Domain(error)) if error.code == ErrorCode::IdempotencyConflict
        ));
        let fresh = stamp("domain.record.append", "k-2", &json!({"x": 2})).unwrap();
        assert_eq!(
            prior(&index, &fresh, index.runs_loaded().unwrap()),
            Ok(None)
        );
    }
}
