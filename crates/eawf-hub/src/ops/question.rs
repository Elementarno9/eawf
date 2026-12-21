//! The question reads: `question.read` answers one question by key, or
//! the questions a filter selects without one. The store holds no
//! question set record yet, so the questions read are the imported
//! pending actions and open questions, answered as their legacy rows.

use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::ProjectCode;
use eawf_model::question_read::{
    LegacyQuestion, LegacyQuestions, QuestionFilter, QuestionReadParams, QuestionView,
};

use super::{Call, Method, Reply, validated};
use crate::index::Index;
use crate::ops::read::question_records;
use crate::registry::Refusal;
use crate::routes::aggregate::{answer_read, is_waiting};

/// The methods this module serves.
pub const METHODS: &[Method] = &[Method {
    name: "question.read",
    handler: read,
}];

/// Answers the question `key`, or the questions the filter selects.
fn read(call: Call) -> Reply {
    Box::pin(async move {
        let request: QuestionReadParams = validated(call.params)?;
        let cwd = request.cwd.clone();
        answer_read(&call.hub, "question.read", &cwd, move |state, _| {
            let project = state.project();
            state.read(|index| match &request.key {
                Some(key) => one(index, project, key).map(QuestionView::One),
                None => Ok(QuestionView::List(LegacyQuestions {
                    legacy: list(index, project, request.status),
                })),
            })
        })
        .await
    })
}

/// Returns the question `key`.
///
/// # Errors
///
/// Refuses with `identity_not_found` when no question has the key.
fn one(index: &Index, project: &ProjectCode, key: &str) -> Result<LegacyQuestion, Refusal> {
    question_records(index, project)
        .into_iter()
        .find(|record| record.key == key)
        .map(|record| LegacyQuestion {
            done: !is_waiting(&record),
            legacy: record.row,
        })
        .ok_or_else(|| {
            Refusal::Domain(DomainError {
                code: ErrorCode::IdentityNotFound,
                message: format!("no question has the key {key}"),
                entity_ref: Some(key.to_owned()),
                guard: None,
                remediation: "run eawf question list to see the questions".to_owned(),
            })
        })
}

/// Returns the rows of the questions `filter` selects; without one, the
/// waiting questions.
fn list(
    index: &Index,
    project: &ProjectCode,
    filter: Option<QuestionFilter>,
) -> Vec<serde_json::Value> {
    question_records(index, project)
        .into_iter()
        .filter(|record| match filter {
            None | Some(QuestionFilter::Waiting) => is_waiting(record),
            Some(QuestionFilter::Sealed) => !is_waiting(record),
        })
        .map(|record| record.row)
        .collect()
}
