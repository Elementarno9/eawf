//! The question operations: `question.open` files a question set as one
//! `question.set` record, and `question.read` answers a set the hub
//! opened, one imported question by key, or the questions a filter
//! selects without one. A list holds the sets the hub opened, and the
//! imported pending actions and open questions as their legacy rows.
//!
//! `question.answer` answers the login question, the only one with a seal
//! effect built. It writes the setting first and seals second: a hub that
//! stops between the two leaves the question waiting, and the same request
//! sent again writes the same value and seals it. The seal is a second
//! `question.set` record, which replaces the set in the index. The pause
//! that waits on the question sees it sealed and ends for every
//! repository of the hub.

use std::collections::HashMap;
use std::sync::Arc;

use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::{Digest, ProjectCode, QuestionKey, QuestionSetKey};
use eawf_model::question::{
    Channel, Gate, OnSeal, Question, QuestionSet, QuestionStatus, Resolution, ResolvedBy, Shown,
    ShownDisplay, ShownExplanation, Via,
};
use eawf_model::question_read::{
    LegacyQuestion, ListedQuestions, OpenOutcome, OpenedSet, QuestionAnswer, QuestionAnswerParams,
    QuestionFilter, QuestionOpenAnswer, QuestionOpenParams, QuestionReadParams, QuestionView,
};
use eawf_store::error::StoreError;
use eawf_store::log::NewRecord;
use eawf_store::record::{Body, QuestionSetOpened, RequestStamp};
use serde_json::json;

use super::config;
use super::domain::{Stop, refused, stamped};
use super::{Call, Method, Reply, result, validated};
use crate::idempotency::prior;
use crate::index::Index;
use crate::ops::read::question_records;
use crate::registry::{Refusal, now};
use crate::repo_state::RepoState;
use crate::resolve::repo_for;
use crate::routes::aggregate::{answer_read, is_waiting};
use crate::server::Hub;

/// The methods this module serves.
pub const METHODS: &[Method] = &[
    Method {
        name: ANSWER,
        handler: answer_question,
    },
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

/// The operation that answers a question.
const ANSWER: &str = "question.answer";

/// The provider whose login the login question sets.
const LOGIN_PROVIDER: &str = "claude";

/// The actor of the record that opens a set: the hub writes it for the
/// asker the set names.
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

/// Seals the answer of the request under its idempotency key.
fn answer_question(call: Call) -> Reply {
    Box::pin(async move {
        let (request, stamp) = stamped::<QuestionAnswerParams>(ANSWER, call.params, |request| {
            &request.idempotency_key
        })?;
        match answered(&call.hub, &request, stamp).await {
            Ok(answer) => result(&answer),
            Err(stop) => refused(ANSWER, stop),
        }
    })
}

/// What `question.answer` found under the repository's mutation guard.
enum Found {
    /// The answers an earlier request under the same key sealed.
    Replay(QuestionAnswer),
    /// A bulk answer that covers no question of the set, all of which wait
    /// on.
    LeftOpen(QuestionSetKey),
    /// The question to seal, by its place in the set, with the option
    /// picked.
    Seal(Box<QuestionSetOpened>, usize, String),
}

/// Answers `request`, stamped `stamp`: sets the picked login in the user
/// file, then seals the login question under the operator that file names.
///
/// # Errors
///
/// Stops with the refusal of the repository lookup, of [`find`], of the
/// user file and of a note over its limit, each before anything is written;
/// with an internal error when the user file cannot be written, which leaves
/// the question waiting; and with the store's refusal when the seal is not
/// written, which leaves the setting written and the question waiting.
async fn answered(
    hub: &Arc<Hub>,
    request: &QuestionAnswerParams,
    stamp: RequestStamp,
) -> Result<QuestionAnswer, Stop> {
    let unbuilt = [
        (!request.added_options.is_empty(), "an added option"),
        (!request.except.is_empty(), "a question left out"),
        (request.channel != Channel::Cli, "a channel other than cli"),
    ];
    if let Some((_, what)) = unbuilt.iter().find(|(asked, _)| *asked) {
        return Err(usage(
            &request.key,
            format!("{ANSWER} with {what} is not built"),
            "answer the login question with a command that eawf question list prints for it",
        ));
    }
    let state = repo_for(hub, &request.cwd).await?;
    let alone = state.mutating().await;
    let runs = state
        .load_runs_locked(&alone)
        .await
        .map_err(|error| store_refusal(&state, &error))?;
    let found = state.read(|index| -> Result<Found, Stop> {
        match prior(index, &stamp, runs)? {
            Some(receipt) => replayed(index, &receipt.entity_ref, request).map(Found::Replay),
            None => find(index, request),
        }
    })?;
    let (mut opened, at, option) = match found {
        Found::Replay(answer) => return Ok(answer),
        Found::LeftOpen(set_key) => {
            return Ok(QuestionAnswer {
                set_key,
                resolutions: Vec::new(),
                jobs: Vec::new(),
                replayed: false,
            });
        }
        Found::Seal(opened, at, option) => (opened, at, option),
    };
    let file = hub.workers.user_config.clone();
    let operator = blocking(move || config::operator(&file)).await?;
    let question = &mut opened.questions[at];
    let resolution = Resolution {
        by: ResolvedBy::Operator(operator.clone()),
        option_ids: vec![option.clone()],
        added_options: Vec::new(),
        note: request.note.get(&question.key).cloned(),
        via: Via::Direct,
        channel: request.channel,
        // The hub cannot tell what the operator read before the reply.
        shown: Shown {
            explanation: ShownExplanation::None,
            display: ShownDisplay::None,
        },
        decision_digest: decision_digest(question)?,
        attestation: None,
        at: now()?,
    };
    question.status = QuestionStatus::Sealed;
    question.resolution = Some(resolution.clone());
    question.on_seal = OnSeal::SetLogin {
        provider: LOGIN_PROVIDER.to_owned(),
        value: option.clone(),
    };
    question.validate().map_err(refusal)?;
    let setting = format!("accounts.{LOGIN_PROVIDER}.auth");
    let (file, key, value) = (
        hub.workers.user_config.clone(),
        setting.clone(),
        option.clone(),
    );
    blocking(move || config::set_user(&file, &key, &value)).await?;
    opened.request = stamp;
    let set_key = opened.set.key.clone();
    let unsealed = |error: StoreError| {
        refusal(DomainError {
            code: error.code(),
            message: format!("{setting} is set to {option}, but the question still waits: {error}"),
            entity_ref: Some(set_key.to_string()),
            guard: None,
            remediation: "run the same command again to seal the question, and run eawf doctor if it fails again"
                .to_owned(),
        })
    };
    state
        .submit(NewRecord {
            actor: format!("operator:{operator}"),
            body: Body::QuestionSet(opened),
        })
        .map_err(&unsealed)?
        .await
        .map_err(&unsealed)?;
    Ok(QuestionAnswer {
        set_key,
        resolutions: vec![resolution],
        jobs: Vec::new(),
        replayed: false,
    })
}

/// Runs `work`, which reads or writes files, off the async threads.
///
/// # Errors
///
/// Stops as `work` does, and with an internal error when it panicked.
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Stop> + Send + 'static,
) -> Result<T, Stop> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| Stop::Internal(error.to_string()))?
}

/// Returns the set of `index` with the key `key`, or that holds the
/// question of that key.
fn holding<'i>(index: &'i Index, key: &str) -> Option<&'i QuestionSetOpened> {
    let sets = index.question_sets();
    sets.get(key).or_else(|| {
        sets.values().find(|opened| {
            opened
                .set
                .questions
                .iter()
                .any(|question| question.as_str() == key)
        })
    })
}

/// Returns the first answer to `request`, from the set `key` its receipt
/// names.
///
/// # Errors
///
/// Stops with an internal error when `index` holds no such set.
fn replayed(
    index: &Index,
    key: &str,
    request: &QuestionAnswerParams,
) -> Result<QuestionAnswer, Stop> {
    let opened = index
        .question_sets()
        .get(key)
        .ok_or_else(|| Stop::Internal(format!("the receipt of {ANSWER} names no set {key}")))?;
    Ok(QuestionAnswer {
        set_key: opened.set.key.clone(),
        resolutions: opened
            .questions
            .iter()
            .filter(|question| request.option_ids.contains_key(&question.key))
            .filter_map(|question| question.resolution.clone())
            .collect(),
        jobs: Vec::new(),
        replayed: true,
    })
}

/// Finds what `request` answers in `index`.
///
/// # Errors
///
/// Refuses with `identity_not_found` a key of no set the hub opened, with
/// `revision_conflict` a revision other than the set's, with
/// `illegal_transition` a question that no longer waits, and with
/// `usage_error` a question other than the login question, a question the
/// key does not name, more than one question at once, a note on a question
/// not answered, no pick, or a pick that is not one option of the question.
fn find(index: &Index, request: &QuestionAnswerParams) -> Result<Found, Stop> {
    let key = request.key.as_str();
    let Some(opened) = holding(index, key) else {
        return Err(refusal(DomainError {
            code: ErrorCode::IdentityNotFound,
            message: format!("the hub opened no question with the key {key}"),
            entity_ref: Some(key.to_owned()),
            guard: None,
            remediation: "run eawf question list to see the questions".to_owned(),
        }));
    };
    let revision = opened.set.revision;
    if request.expected_revision != revision {
        return Err(refusal(DomainError {
            code: ErrorCode::RevisionConflict,
            message: format!(
                "{} is at revision {revision}, not {}",
                opened.set.key, request.expected_revision
            ),
            entity_ref: Some(opened.set.key.to_string()),
            guard: None,
            remediation: format!("read it again with eawf question show {key}, then reply"),
        }));
    }
    let named =
        |question: &Question| opened.set.key.as_str() == key || question.key.as_str() == key;
    let is_login = |question: &Question| {
        question.gate == Gate::Login
            && matches!(&question.on_seal, OnSeal::SetLogin { provider, .. } if provider == LOGIN_PROVIDER)
    };
    if let Some(other) = opened
        .questions
        .iter()
        .find(|question| named(question) && !is_login(question))
    {
        return Err(usage(
            other.key.as_str(),
            format!(
                "{} is not the login question; no other answer is built",
                other.key
            ),
            "run eawf question list to see the login question",
        ));
    }
    let mut picks = request.option_ids.iter();
    let Some((picked, ids)) = picks.next() else {
        if !request.all_recommended || !request.note.is_empty() {
            return Err(usage(
                key,
                format!("no option is picked for {key}"),
                "add --pick and the option you choose",
            ));
        }
        // The login question never takes a bulk answer.
        return Ok(Found::LeftOpen(opened.set.key.clone()));
    };
    if picks.next().is_some() {
        return Err(usage(
            key,
            "more than one question is answered at once".to_owned(),
            "answer one question at a time",
        ));
    }
    let Some((at, question)) = opened
        .questions
        .iter()
        .enumerate()
        .find(|(_, question)| question.key == *picked && named(question))
    else {
        return Err(usage(
            key,
            format!("{picked} is not a question of {key}"),
            "run eawf question list to see the questions",
        ));
    };
    if let Some(other) = request.note.keys().find(|noted| *noted != picked) {
        return Err(usage(
            key,
            format!("the note is on {other}, which is not answered"),
            "send the note on the question answered",
        ));
    }
    let offered: Vec<&str> = question
        .options
        .iter()
        .map(|option| option.id.as_str())
        .collect();
    let valid = format!("valid values: {}", offered.join(", "));
    if question.status != QuestionStatus::Waiting {
        let how = question
            .resolution
            .as_ref()
            .map_or_else(String::new, |sealed| match &sealed.by {
                ResolvedBy::Operator(operator) => {
                    format!(": {} by {operator}", sealed.option_ids.join(", "))
                }
                ResolvedBy::Policy { .. } | ResolvedBy::WindowDefault { .. } => {
                    format!(": {}", sealed.option_ids.join(", "))
                }
            });
        return Err(refusal(DomainError {
            code: ErrorCode::IllegalTransition,
            message: format!("{picked} no longer waits for an answer{how}"),
            entity_ref: Some(picked.to_string()),
            guard: None,
            remediation: format!(
                "change the login with eawf config set --user accounts.{LOGIN_PROVIDER}.auth and the value you choose; {valid}"
            ),
        }));
    }
    match ids.as_slice() {
        [id] if offered.contains(&id.as_str()) => {
            Ok(Found::Seal(Box::new(opened.clone()), at, id.clone()))
        }
        [id] => Err(usage(
            picked.as_str(),
            format!("{picked} has no option {id}"),
            &valid,
        )),
        _ => Err(usage(
            picked.as_str(),
            format!("{picked} takes exactly one option, not {}", ids.len()),
            &valid,
        )),
    }
}

/// Returns the digest over what the operator decided on: the question, its
/// options with their effects, and the digest it is bound to.
///
/// # Errors
///
/// Stops with an internal error when the digest does not form.
fn decision_digest(question: &Question) -> Result<Digest, Stop> {
    let options: Vec<_> = question
        .options
        .iter()
        .map(|option| json!({"id": option.id, "label": option.label, "effect": option.effect}))
        .collect();
    let decided = json!({
        "key": question.key,
        "revision": question.revision,
        "question": question.question,
        "select": question.select,
        "options": options,
        "bound_digest": question.bound_digest,
    });
    RequestStamp::new(ANSWER, "", &decided)
        .map(|stamp| stamp.digest)
        .map_err(|error| Stop::Internal(error.to_string()))
}

/// A `usage_error` refusal about `entity_ref`.
fn usage(entity_ref: &str, message: String, remediation: &str) -> Stop {
    refusal(DomainError {
        code: ErrorCode::UsageError,
        message,
        entity_ref: Some(entity_ref.to_owned()),
        guard: None,
        remediation: remediation.to_owned(),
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
                Some(key) => match holding(index, key) {
                    Some(opened) => Ok(QuestionView::Set(Box::new(open_set(opened)))),
                    None => one(index, project, key).map(QuestionView::One),
                },
                None => Ok(QuestionView::List(ListedQuestions {
                    sets: index
                        .question_sets()
                        .values()
                        .map(open_set)
                        .filter(|opened| {
                            opened.done == (request.status == Some(QuestionFilter::Sealed))
                        })
                        .collect(),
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
