//! The question operations: `question.open` files a question set as one
//! `question.set` record, and `question.read` answers a set the hub
//! opened, one imported question by key, or the questions a filter
//! selects without one. A list holds the imported pending actions and
//! open questions, answered as their legacy rows.

use std::collections::HashMap;
use std::sync::Arc;

use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::{ProjectCode, QuestionKey, QuestionSetKey};
use eawf_model::question::{Question, QuestionSet, QuestionStatus};
use eawf_model::question_read::{
    LegacyQuestion, LegacyQuestions, OpenOutcome, OpenedSet, QuestionFilter, QuestionOpenAnswer,
    QuestionOpenParams, QuestionReadParams, QuestionView,
};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, QuestionSetOpened, RequestStamp};

use super::domain::{Stop, refused, stamped};
use super::{Call, Method, Reply, result, validated};
use crate::idempotency::prior;
use crate::index::Index;
use crate::ops::read::question_records;
use crate::registry::Refusal;
use crate::repo_state::RepoState;
use crate::resolve::repo_for;
use crate::routes::aggregate::{answer_read, is_waiting};
use crate::server::Hub;

/// The methods this module serves.
pub const METHODS: &[Method] = &[
    Method {
        name: OPEN,
        handler: open,
    },
    Method {
        name: "question.read",
        handler: read,
    },
];

/// The operation that opens a question set.
const OPEN: &str = "question.open";

/// The actor of a `question.set` record: the hub writes it for the asker
/// the set names.
const HUB_ACTOR: &str = "hub";

/// The key prefixes of a question set and of a question.
const SET_PREFIX: &str = "QSET-";
const QUESTION_PREFIX: &str = "ACT-";

/// Opens the set of the request under its idempotency key.
fn open(call: Call) -> Reply {
    Box::pin(async move {
        let (request, stamp) =
            stamped::<QuestionOpenParams>(OPEN, call.params, |request| &request.idempotency_key)?;
        match opened(&call.hub, request, stamp).await {
            Ok(answer) => result(&answer),
            Err(stop) => refused(OPEN, stop),
        }
    })
}

/// What `question.open` found under the repository's mutation guard.
enum Decided {
    /// The set an earlier request under the same key opened.
    Replay(QuestionOpenAnswer),
    /// The record to write.
    Write(Box<QuestionSetOpened>),
}

/// Opens the set of `request`, stamped `stamp`, in the repository its `cwd`
/// lies in, as [`opened_in`] does.
///
/// # Errors
///
/// Stops with the refusal of the repository lookup, and as [`opened_in`]
/// does.
pub(crate) async fn opened(
    hub: &Arc<Hub>,
    request: QuestionOpenParams,
    stamp: RequestStamp,
) -> Result<QuestionOpenAnswer, Stop> {
    let state = repo_for(hub, &request.cwd).await?;
    opened_in(&state, request, stamp).await
}

/// Writes the set of `request`, stamped `stamp`, in the repository `state`,
/// unless a request under its key already opened one, and answers its keys.
/// A caller that holds the repository opens its question here also while the
/// hub drains, when the lookup refuses.
///
/// # Errors
///
/// Stops with the refusal of a set that fails [`QuestionSet::validate`] or
/// holds a question that is not waiting, of an idempotency key used for
/// another request, and of the store when the record is not written.
pub(crate) async fn opened_in(
    state: &RepoState,
    request: QuestionOpenParams,
    stamp: RequestStamp,
) -> Result<QuestionOpenAnswer, Stop> {
    let alone = state.mutating().await;
    // The receipts of every mutation are checked, and a Run move may hold
    // one, so the run stream is taken first.
    let runs = state
        .load_runs_locked(&alone)
        .await
        .map_err(|error| store_refusal(state, &error))?;
    let decided = state.read(|index| -> Result<Decided, Stop> {
        if let Some(receipt) = prior(index, &stamp, runs)? {
            let opened = index
                .question_sets()
                .get(&receipt.entity_ref)
                .ok_or_else(|| {
                    Stop::Internal(format!(
                        "the receipt of {} names no question set",
                        stamp.idempotency_key
                    ))
                })?;
            return Ok(Decided::Replay(answer(opened, true)));
        }
        let (set, questions) = keyed(index, state.project(), request.set, request.questions)?;
        Ok(Decided::Write(Box::new(QuestionSetOpened {
            request: stamp,
            set,
            questions,
        })))
    })?;
    let opened = match decided {
        Decided::Replay(answer) => return Ok(answer),
        Decided::Write(opened) => opened,
    };
    let answer = answer(&opened, false);
    state
        .submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body: Body::QuestionSet(opened),
        })
        .map_err(|error| store_refusal(state, &error))?
        .await
        .map_err(|error| store_refusal(state, &error))?;
    Ok(answer)
}

/// Returns the answer of `question.open` for the set `opened`.
fn answer(opened: &QuestionSetOpened, replayed: bool) -> QuestionOpenAnswer {
    QuestionOpenAnswer {
        set_key: opened.set.key.clone(),
        questions: opened.set.questions.clone(),
        outcome: OpenOutcome::Asked,
        replayed,
    }
}

/// Checks `set` against `questions` and gives the set the next free set
/// key and each question the next free question key in `index`, past
/// every imported pending action, rewriting the set's list and every
/// `depends_on` to match.
///
/// # Errors
///
/// Refuses with the refusals of [`QuestionSet::validate`], with
/// `schema_validation_failed` for a question that is not `waiting` or
/// carries a resolution, and stops with an internal error when the four
/// digits of a key run out.
fn keyed(
    index: &Index,
    project: &ProjectCode,
    mut set: QuestionSet,
    mut questions: Vec<Question>,
) -> Result<(QuestionSet, Vec<Question>), Stop> {
    set.validate(&questions).map_err(refusal)?;
    if let Some(question) = questions.iter().find(|question| {
        question.status != QuestionStatus::Waiting || question.resolution.is_some()
    }) {
        return Err(refusal(DomainError {
            code: ErrorCode::SchemaValidationFailed,
            message: format!(
                "question {} is not open: a question opens waiting, without a resolution",
                question.key
            ),
            entity_ref: Some(question.key.to_string()),
            guard: None,
            remediation: "send each question with status WAITING and resolution null".to_owned(),
        }));
    }
    let sets = index.question_sets();
    let last_set = sets
        .keys()
        .filter_map(|key| number(key, SET_PREFIX))
        .max()
        .unwrap_or(0);
    let last_question = question_records(index, project)
        .iter()
        .filter_map(|record| number(&record.key, QUESTION_PREFIX))
        .chain(
            sets.values()
                .flat_map(|opened| &opened.set.questions)
                .filter_map(|key| number(key.as_str(), QUESTION_PREFIX)),
        )
        .max()
        .unwrap_or(0);
    let mut renamed = HashMap::new();
    for (at, question) in (1..).zip(&mut questions) {
        let key: QuestionKey = minted(QUESTION_PREFIX, last_question + at)?;
        renamed.insert(question.key.clone(), key.clone());
        question.key = key;
    }
    for question in &mut questions {
        for dependency in &mut question.depends_on {
            // The set validated, so every dependency names a question of it.
            dependency.question = renamed[&dependency.question].clone();
        }
    }
    set.key = minted::<QuestionSetKey>(SET_PREFIX, last_set + 1)?;
    set.questions = questions
        .iter()
        .map(|question| question.key.clone())
        .collect();
    Ok((set, questions))
}

/// Returns the number of `key` when it is a key of `prefix`.
fn number(key: &str, prefix: &str) -> Option<u32> {
    key.strip_prefix(prefix)?.parse().ok()
}

/// Spells the key of `prefix` and `number` in four digits.
///
/// # Errors
///
/// Stops with an internal error past 9999, which four digits cannot hold.
fn minted<K: std::str::FromStr>(prefix: &str, number: u32) -> Result<K, Stop> {
    format!("{prefix}{number:04}")
        .parse()
        .map_err(|_| Stop::Internal(format!("no {prefix} key is left past {number:04}")))
}

/// Stops with the domain refusal `error`.
fn refusal(error: DomainError) -> Stop {
    Stop::Refused(vec![error])
}

/// The refusal of a store failure while the set of `state` was written: a
/// typed refusal with the store's code, never an internal error.
fn store_refusal(state: &RepoState, error: &StoreError) -> Stop {
    refusal(DomainError {
        code: error.code(),
        message: error.to_string(),
        entity_ref: Some(state.project().to_string()),
        guard: None,
        remediation: "nothing was written; retry, and run eawf doctor if it fails again".to_owned(),
    })
}

/// Answers the question set or question `key`, or the questions the
/// filter selects.
fn read(call: Call) -> Reply {
    Box::pin(async move {
        let request: QuestionReadParams = validated(call.params)?;
        let cwd = request.cwd.clone();
        answer_read(&call.hub, "question.read", &cwd, move |state, _| {
            let project = state.project();
            state.read(|index| match &request.key {
                Some(key) => match index.question_sets().get(key) {
                    Some(opened) => Ok(QuestionView::Set(Box::new(open_set(opened)))),
                    None => one(index, project, key).map(QuestionView::One),
                },
                None => Ok(QuestionView::List(LegacyQuestions {
                    legacy: list(index, project, request.status),
                })),
            })
        })
        .await
    })
}

/// Returns the set `opened` as `question.read` answers it.
fn open_set(opened: &QuestionSetOpened) -> OpenedSet {
    OpenedSet {
        set: opened.set.clone(),
        questions: opened.questions.clone(),
        done: !opened.questions.iter().any(|question| {
            matches!(
                question.status,
                QuestionStatus::Created | QuestionStatus::Waiting
            )
        }),
    }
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
