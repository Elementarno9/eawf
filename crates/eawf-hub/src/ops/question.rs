//! The question operations: `question.open` files a question set as one
//! `question.set` record, and `question.read` answers a set the hub
//! opened, one imported question by key, or the questions a filter
//! selects without one. A list holds the sets the hub opened, and the
//! imported pending actions and open questions as their legacy rows.
//!
//! `question.answer` answers any question the hub opened. [`seal`] files
//! the answers as a second `question.set` record, which replaces the set in
//! the index, and has [`effect`] run what an answer starts: what cannot
//! take place is found before the record is written, so its question stays
//! waiting. The pause that waits on a login question sees it sealed and
//! ends for every repository of the hub.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use eawf_model::error::{DomainError, ErrorCode};
use eawf_model::keys::{Digest, ProjectCode, QuestionKey, QuestionSetKey};
use eawf_model::question::{
    Channel, Dependency, OnSeal, OptionEffect, Question, QuestionKind, QuestionSet, QuestionStatus,
    Resolution, ResolvedBy, Select, Shown, ShownDisplay, ShownExplanation, Via,
};
use eawf_model::question_read::{
    LegacyQuestion, ListedQuestions, OpenOutcome, OpenedSet, QuestionAnswer, QuestionAnswerParams,
    QuestionFilter, QuestionOpenAnswer, QuestionOpenParams, QuestionReadParams, QuestionView,
};
use eawf_store::error::StoreError;
use eawf_store::log::{NewRecord, STATE_BODY_CAP};
use eawf_store::record::{Body, QuestionSetOpened, RequestStamp};
use serde_json::json;
use tokio::sync::MutexGuard;

use super::domain::{Stop, refused, stamped};
use super::effect::{self, Prepared};
use super::{Call, Method, Reply, config, result, validated};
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
pub(crate) const OPEN: &str = "question.open";

/// The operation that answers a question.
const ANSWER: &str = "question.answer";

/// The actor of the record that opens a set: the hub writes it for the
/// asker the set names.
const HUB_ACTOR: &str = "hub";

/// The key prefixes of a question set and of a question.
const SET_PREFIX: &str = "QSET-";
const QUESTION_PREFIX: &str = "ACT-";

/// The bytes an answer without a note adds to the record of its set, with
/// room to spare.
const ANSWER_ROOM: usize = 1024;

/// Opens the set of the request under its idempotency key. A client asks
/// only for choices: the hub alone opens an approval and a question whose
/// answer makes the hub act.
fn open(call: Call) -> Reply {
    Box::pin(async move {
        let (request, stamp) =
            stamped::<QuestionOpenParams>(OPEN, call.params, |request| &request.idempotency_key)?;
        if let Some(question) = request.questions.iter().find(|question| {
            question.kind == QuestionKind::Approval
                || !matches!(
                    question.on_seal,
                    OnSeal::None {} | OnSeal::RecordDecision { .. }
                )
        }) {
            let stop = usage(
                question.key.as_str(),
                format!(
                    "{} is an approval or starts an effect, and only the hub opens those",
                    question.key
                ),
                "ask a fork or a decision with on_seal None or RecordDecision, or run the verb that needs the approval",
            );
            return refused(OPEN, stop);
        }
        match opened(&call.hub, request, stamp).await {
            Ok(answer) => result(&answer),
            Err(stop) => refused(OPEN, stop),
        }
    })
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
/// Stops with the refusal of an idempotency key used for another request,
/// and as [`filed`] does.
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
    let replay = state.read(|index| -> Result<Option<QuestionOpenAnswer>, Stop> {
        let Some(receipt) = prior(index, &stamp, runs)? else {
            return Ok(None);
        };
        let opened = index
            .question_sets()
            .get(&receipt.entity_ref)
            .ok_or_else(|| {
                Stop::Internal(format!(
                    "the receipt of {} names no question set",
                    stamp.idempotency_key
                ))
            })?;
        Ok(Some(answer(opened, true)))
    })?;
    if let Some(answer) = replay {
        return Ok(answer);
    }
    let opened = filed(state, &alone, stamp, request.set, request.questions).await?;
    Ok(answer(&opened, false))
}

/// Writes the set `set` of `questions` under fresh keys, stamped `stamp`,
/// in the repository `state`, whose mutation guard is `_alone`, and returns
/// it as written.
///
/// # Errors
///
/// Stops with the refusal of a set that fails [`QuestionSet::validate`],
/// holds a question that is not waiting or one whose effect the hub cannot
/// run, or is too large to be read back and answered, and with that of the
/// store when the record is not written.
pub(crate) async fn filed(
    state: &RepoState,
    _alone: &MutexGuard<'_, ()>,
    stamp: RequestStamp,
    set: QuestionSet,
    questions: Vec<Question>,
) -> Result<QuestionSetOpened, Stop> {
    let (set, questions) = state.read(|index| keyed(index, state.project(), set, questions))?;
    let opened = QuestionSetOpened {
        request: stamp,
        set,
        questions,
    };
    fits_open(&opened)?;
    state
        .submit(NewRecord {
            actor: HUB_ACTOR.to_owned(),
            body: Body::QuestionSet(Box::new(opened.clone())),
        })
        .map_err(|error| store_refusal(state, &error))?
        .await
        .map_err(|error| store_refusal(state, &error))?;
    Ok(opened)
}

/// Accepts the set `opened` when its record is one the index reads back,
/// also once each of its questions holds an answer.
///
/// # Errors
///
/// Refuses with `schema_validation_failed` a set over that size.
pub(crate) fn fits_open(opened: &QuestionSetOpened) -> Result<(), Stop> {
    fits(
        opened,
        opened.questions.len() * ANSWER_ROOM,
        "ask fewer questions at once, or shorten their texts",
    )
}

/// Accepts the set `opened` when its record leaves `room` bytes under the
/// cap of a body the log keeps inline: the index does not read a larger one.
fn fits(opened: &QuestionSetOpened, room: usize, remediation: &str) -> Result<(), Stop> {
    let body = Body::QuestionSet(Box::new(opened.clone()));
    let bytes = serde_json::to_vec(&body)
        .map_err(|error| Stop::Internal(error.to_string()))?
        .len();
    if bytes + room <= STATE_BODY_CAP {
        return Ok(());
    }
    Err(refusal(DomainError {
        code: ErrorCode::SchemaValidationFailed,
        message: format!(
            "the question set {} takes {bytes} bytes, and one record holds {STATE_BODY_CAP} with its answers",
            opened.set.key
        ),
        entity_ref: Some(opened.set.key.to_string()),
        guard: None,
        remediation: remediation.to_owned(),
    }))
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
/// carries a resolution and for one whose effect is not built, and stops
/// with an internal error when the four digits of a key run out.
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
    if let Some(question) = questions
        .iter()
        .find(|question| !effect::is_built(&question.on_seal))
    {
        return Err(refusal(DomainError {
            code: ErrorCode::SchemaValidationFailed,
            message: format!(
                "question {} starts an effect that is not built in this release",
                question.key
            ),
            entity_ref: Some(question.key.to_string()),
            guard: None,
            remediation: "ask it once a later release runs the effect".to_owned(),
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
    /// The answers an earlier request under the same key sealed, with their
    /// set.
    Replay(QuestionAnswer, Box<QuestionSetOpened>),
    /// A bulk answer that covers no question of the set, all of which wait
    /// on.
    LeftOpen(QuestionSetKey),
    /// The set, and the options picked for each question to seal, by the
    /// question's place in it.
    Seal(Box<QuestionSetOpened>, Picks),
}

/// The options picked for the questions of a set, by their place in it.
type Picks = BTreeMap<usize, Pick>;

/// The options picked for one question.
struct Pick {
    option_ids: Vec<String>,
    via: Via,
}

/// Answers `request`, stamped `stamp`, under the operator the user file
/// names, and runs what the answers start. A request sent again also
/// finishes an effect that did not happen after its seal.
///
/// # Errors
///
/// Stops with the refusal of the repository lookup, of [`find`] and of the
/// user file, and as [`seal`] does.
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
            "pick options the question offers with eawf question reply",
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
            Some(receipt) => replayed(index, &receipt.entity_ref, request),
            None => find(index, request),
        }
    })?;
    let (mut opened, picks) = match found {
        Found::Replay(answer, opened) => {
            effect::finish(hub, &state, &alone, &opened).await?;
            return Ok(answer);
        }
        Found::LeftOpen(set_key) => {
            return Ok(QuestionAnswer {
                set_key,
                resolutions: Vec::new(),
                jobs: Vec::new(),
                replayed: false,
            });
        }
        Found::Seal(opened, picks) => (opened, picks),
    };
    let file = hub.workers.user_config.clone();
    let operator = effect::blocking(move || config::operator(&file)).await?;
    let mut answers = Vec::new();
    for (at, pick) in picks {
        let question = &opened.questions[at];
        let resolution = Resolution {
            by: ResolvedBy::Operator(operator.clone()),
            option_ids: pick.option_ids,
            added_options: Vec::new(),
            note: request.note.get(&question.key).cloned(),
            via: pick.via,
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
        answers.push((at, resolution));
    }
    opened.request = stamp;
    let set_key = opened.set.key.clone();
    let resolutions = answers.iter().map(|(_, answer)| answer.clone()).collect();
    let actor = format!("operator:{operator}");
    seal(hub, &state, &alone, opened, answers, actor).await?;
    Ok(QuestionAnswer {
        set_key,
        resolutions,
        jobs: Vec::new(),
        replayed: false,
    })
}

/// Seals each of `answers`, a resolution beside the place of its question,
/// in the set `opened` with one record of `actor`, stamped with the request
/// the set carries, then runs what they start. An answer that asks for a
/// revision withdraws its question and stays with it. `alone` is the
/// mutation guard of the repository `state`; the caller checked under it
/// that every question waits and offers the options picked.
///
/// # Errors
///
/// Stops with the refusals of [`Question::validate`], of a set grown too
/// large and of an effect that cannot take place, each with nothing sealed;
/// with the store's refusal when the record is not written, which leaves
/// the questions waiting and a login it answers set; and as [`effect::run`]
/// does once the questions are sealed.
pub(crate) async fn seal(
    hub: &Hub,
    state: &Arc<RepoState>,
    alone: &MutexGuard<'_, ()>,
    mut opened: Box<QuestionSetOpened>,
    answers: Vec<(usize, Resolution)>,
    actor: String,
) -> Result<(), Stop> {
    let mut places = Vec::new();
    for (at, resolution) in answers {
        let question = &mut opened.questions[at];
        if let (OnSeal::SetLogin { value, .. }, Some(option)) =
            (&mut question.on_seal, resolution.option_ids.first())
        {
            value.clone_from(option);
        }
        question.resolution = Some(resolution);
        question.status = if question.outcome() == Some(OptionEffect::Revise) {
            QuestionStatus::Withdrawn
        } else {
            QuestionStatus::Sealed
        };
        question.validate().map_err(refusal)?;
        places.push(at);
    }
    fits(&opened, 0, "shorten the note")?;
    let mut prepared = Vec::new();
    for at in places {
        prepared.push(effect::prepare(hub, state, alone, &opened.questions[at]).await?);
    }
    let set_key = opened.set.key.clone();
    let written = match state.submit(NewRecord {
        actor,
        body: Body::QuestionSet(opened),
    }) {
        Ok(acknowledgement) => acknowledgement.await.map(drop),
        Err(error) => Err(error),
    };
    if let Err(error) = written {
        return Err(unsealed(state, &set_key, &prepared, &error));
    }
    for effect in prepared {
        effect::run(state, alone, effect).await?;
    }
    Ok(())
}

/// The refusal of the store failure `error` that left the set `set_key` of
/// `state` waiting. It names a login of `prepared`, which is set already.
fn unsealed(
    state: &RepoState,
    set_key: &QuestionSetKey,
    prepared: &[Prepared],
    error: &StoreError,
) -> Stop {
    let login = prepared.iter().find_map(|effect| match effect {
        Prepared::LoginSet(setting, value) => Some((setting, value)),
        Prepared::Done | Prepared::Apply(_) => None,
    });
    let Some((setting, value)) = login else {
        return store_refusal(state, error);
    };
    refusal(DomainError {
        code: error.code(),
        message: format!("{setting} is set to {value}, but the question still waits: {error}"),
        entity_ref: Some(set_key.to_string()),
        guard: None,
        remediation:
            "run the same command again to seal the question, and run eawf doctor if it fails again"
                .to_owned(),
    })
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
fn replayed(index: &Index, key: &str, request: &QuestionAnswerParams) -> Result<Found, Stop> {
    let opened = index
        .question_sets()
        .get(key)
        .ok_or_else(|| Stop::Internal(format!("the receipt of {ANSWER} names no set {key}")))?;
    let covered = |question: &Question, resolution: &Resolution| {
        request.option_ids.contains_key(&question.key)
            || (request.all_recommended
                && resolution.via == Via::Bulk
                && is_named(opened, &request.key, question))
    };
    let answer = QuestionAnswer {
        set_key: opened.set.key.clone(),
        resolutions: opened
            .questions
            .iter()
            .filter_map(|question| Some((question, question.resolution.as_ref()?)))
            .filter(|(question, resolution)| covered(question, resolution))
            .map(|(_, resolution)| resolution.clone())
            .collect(),
        jobs: Vec::new(),
        replayed: true,
    };
    Ok(Found::Replay(answer, Box::new(opened.clone())))
}

/// Whether `key`, that of the set `opened` or of one question, names
/// `question` of the set.
fn is_named(opened: &QuestionSetOpened, key: &str, question: &Question) -> bool {
    opened.set.key.as_str() == key || question.key.as_str() == key
}

/// Finds what `request` answers in `index`.
///
/// # Errors
///
/// Refuses with `identity_not_found` a key of no set the hub opened, with
/// `revision_conflict` a revision other than the set's, with
/// `illegal_transition` a question that no longer waits, and with
/// `usage_error` a question the key does not name, no pick, a pick that is
/// no option of its question, more or fewer picks than it takes, a question
/// whose dependency is not met, a note on a question that is not answered
/// or takes none, and a request for changes without a note.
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
    let mut picks = Picks::new();
    for (picked, option_ids) in &request.option_ids {
        let mut questions = opened.questions.iter().enumerate();
        let Some((at, question)) = questions
            .find(|(_, question)| question.key == *picked && is_named(opened, key, question))
        else {
            return Err(usage(
                key,
                format!("{picked} is not a question of {key}"),
                "run eawf question list to see the questions",
            ));
        };
        check_pick(question, option_ids)?;
        let pick = Pick {
            option_ids: option_ids.clone(),
            via: Via::Direct,
        };
        picks.insert(at, pick);
    }
    if request.all_recommended {
        if opened.set.bulk.all_recommended {
            add_recommended(opened, key, &mut picks);
        }
    } else if picks.is_empty() {
        return Err(usage(
            key,
            format!("no option is picked for {key}"),
            "add --pick and the option you choose",
        ));
    }
    let answered = |noted: &QuestionKey| picks.keys().any(|at| opened.questions[*at].key == *noted);
    if let Some(other) = request.note.keys().find(|noted| !answered(noted)) {
        return Err(usage(
            key,
            format!("the note is on {other}, which is not answered"),
            "send the note on the question answered",
        ));
    }
    for (at, pick) in &picks {
        let question = &opened.questions[*at];
        check_dependencies(opened, &picks, question)?;
        check_note(question, pick, request.note.get(&question.key))?;
    }
    if picks.is_empty() {
        return Ok(Found::LeftOpen(opened.set.key.clone()));
    }
    Ok(Found::Seal(Box::new(opened.clone()), picks))
}

/// Checks that `question` waits and takes `option_ids` as its answer.
///
/// # Errors
///
/// Refuses with `illegal_transition` a question that no longer waits, and
/// with `usage_error` a wrong number of options, an unknown one and one
/// named twice.
fn check_pick(question: &Question, option_ids: &[String]) -> Result<(), Stop> {
    let picked = &question.key;
    let offered: Vec<&str> = question
        .options
        .iter()
        .map(|option| option.id.as_str())
        .collect();
    let valid = format!("valid values: {}", offered.join(", "));
    if question.status != QuestionStatus::Waiting {
        return Err(refusal(DomainError {
            code: ErrorCode::IllegalTransition,
            message: format!(
                "{picked} no longer waits for an answer{}",
                settled_by(question)
            ),
            entity_ref: Some(picked.to_string()),
            guard: None,
            remediation: if let OnSeal::SetLogin { provider, .. } = &question.on_seal {
                format!(
                    "change the login with eawf config set --user accounts.{provider}.auth and the value you choose; {valid}"
                )
            } else {
                "run eawf question list to see the questions that wait".to_owned()
            },
        }));
    }
    let (fewest, most) = bounds(question);
    if !(fewest..=most).contains(&option_ids.len()) {
        let takes = if (fewest, most) == (1, 1) {
            "exactly one option".to_owned()
        } else {
            format!("{fewest} to {most} options")
        };
        return Err(usage(
            picked.as_str(),
            format!("{picked} takes {takes}, not {}", option_ids.len()),
            &valid,
        ));
    }
    for (at, id) in option_ids.iter().enumerate() {
        if !offered.contains(&id.as_str()) {
            return Err(usage(
                picked.as_str(),
                format!("{picked} has no option {id}"),
                &valid,
            ));
        }
        if option_ids[..at].contains(id) {
            return Err(usage(
                picked.as_str(),
                format!("option {id} of {picked} is picked twice"),
                &valid,
            ));
        }
    }
    Ok(())
}

/// How `question`, which no longer waits, was settled, as the end of a
/// sentence.
fn settled_by(question: &Question) -> String {
    let Some(sealed) = &question.resolution else {
        return ": it was withdrawn".to_owned();
    };
    let options = sealed.option_ids.join(", ");
    match &sealed.by {
        ResolvedBy::Operator(operator) => format!(": {options} by {operator}"),
        ResolvedBy::Policy { .. } | ResolvedBy::WindowDefault { .. } => format!(": {options}"),
    }
}

/// The fewest and the most options an answer to `question` picks.
fn bounds(question: &Question) -> (usize, usize) {
    // A count that does not fit is over any number of options.
    let count = |bound: u32| usize::try_from(bound).unwrap_or(usize::MAX);
    match question.select {
        Select::Single => (1, 1),
        Select::Multi => (
            question.min_select.map_or(0, count),
            question.max_select.map_or(question.options.len(), count),
        ),
    }
}

/// Adds to `picks` the recommended options of every question of `opened`
/// that `key` names, a bulk answer may cover and that applies, given the
/// answers so far. A question is left out when it recommends nothing, a
/// request for changes or a number of options it does not take; an approval
/// always is.
fn add_recommended(opened: &QuestionSetOpened, key: &str, picks: &mut Picks) {
    loop {
        let more: Picks = opened
            .questions
            .iter()
            .enumerate()
            .filter(|(at, question)| {
                !picks.contains_key(at)
                    && is_named(opened, key, question)
                    && question.status == QuestionStatus::Waiting
                    && question.bulk_eligible
                    && question.kind != QuestionKind::Approval
                    && check_dependencies(opened, picks, question).is_ok()
            })
            .filter_map(|(at, question)| {
                let recommended = || question.options.iter().filter(|option| option.recommended);
                let (fewest, most) = bounds(question);
                let taken = recommended().count();
                let covers = taken > 0
                    && (fewest..=most).contains(&taken)
                    && recommended().all(|option| option.effect != OptionEffect::Revise);
                let pick = || Pick {
                    option_ids: recommended().map(|option| option.id.clone()).collect(),
                    via: Via::Bulk,
                };
                covers.then(|| (at, pick()))
            })
            .collect();
        if more.is_empty() {
            return;
        }
        picks.extend(more);
    }
}

/// Checks that each question `question` depends on is answered, in the set
/// `opened` or by `picks`, with an option that makes it apply.
///
/// # Errors
///
/// Refuses with `usage_error`, naming the first question that is not.
fn check_dependencies(
    opened: &QuestionSetOpened,
    picks: &Picks,
    question: &Question,
) -> Result<(), Stop> {
    let is_met = |dependency: &Dependency| {
        let mut questions = opened.questions.iter().enumerate();
        questions.any(|(at, other)| {
            let sealed = || {
                other
                    .resolution
                    .as_ref()
                    .filter(|_| other.status == QuestionStatus::Sealed)
                    .map(|resolution| &resolution.option_ids)
            };
            let answer = picks.get(&at).map(|pick| &pick.option_ids);
            other.key == dependency.question
                && answer
                    .or_else(sealed)
                    .is_some_and(|ids| ids.iter().any(|id| dependency.any_of.contains(id)))
        })
    };
    let Some(unmet) = question.depends_on.iter().find(|needed| !is_met(needed)) else {
        return Ok(());
    };
    Err(usage(
        question.key.as_str(),
        format!(
            "{} applies only once {} is answered with {}",
            question.key,
            unmet.question,
            unmet.any_of.join(" or ")
        ),
        "answer that question first, or together with this one",
    ))
}

/// Checks the `note` on the answer `pick` of `question`.
///
/// # Errors
///
/// Refuses with `usage_error` a note the question does not take, and a
/// request for changes that says nothing.
fn check_note(question: &Question, pick: &Pick, note: Option<&String>) -> Result<(), Stop> {
    let key = question.key.as_str();
    if note.is_some() && !question.allow_note {
        let message = format!("{key} takes no note");
        return Err(usage(key, message, "reply without --note"));
    }
    let revises = question.options.iter().any(|option| {
        option.effect == OptionEffect::Revise && pick.option_ids.contains(&option.id)
    });
    if revises && note.is_none_or(|note| note.trim().is_empty()) {
        return Err(usage(
            key,
            format!("{} of {key} needs a note", pick.option_ids.join(", ")),
            "add --note and what is to change",
        ));
    }
    Ok(())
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
    effect::digest_of(&decided)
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

#[cfg(test)]
mod tests {
    use eawf_model::error::ErrorCode;
    use eawf_model::question::{OnSeal, login_question};

    use super::keyed;
    use crate::index::Index;
    use crate::ops::domain::Stop;

    #[test]
    fn a_question_whose_effect_is_not_built_does_not_open() {
        let (set, mut question) = login_question("claude.ai").unwrap();
        let project = "ABC".parse().unwrap();
        let index = Index::default();
        assert!(keyed(&index, &project, set.clone(), vec![question.clone()]).is_ok());

        question.on_seal = OnSeal::ShipOpen {
            milestone: "MLS-0001".parse().unwrap(),
        };
        let opened = keyed(&index, &project, set, vec![question]);
        assert!(
            matches!(
                &opened,
                Err(Stop::Refused(errors))
                    if errors[0].code == ErrorCode::SchemaValidationFailed
                        && errors[0].message.contains("not built")
            ),
            "{opened:?}"
        );
    }
}
