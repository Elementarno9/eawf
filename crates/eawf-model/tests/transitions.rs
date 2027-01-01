//! The status sets and edge tables of every entity, who may take each edge,
//! the two guards and the shape of `TransitionRequest`.

use std::collections::BTreeSet;

use eawf_model::error::ErrorCode;
use eawf_model::keys::MilestoneKey;
use eawf_model::status::{
    Actor, BatchStatus, EntityRef, EntityStatus, GuardContext, HubStep, Lifecycle, MilestoneStatus,
    PlanRevisionStatus, QuestionStatus, RunStatus, Status, TaskStatus, TrackStatus,
    TransitionOutcome, TransitionRefusal, TransitionRequest, check_transition,
};
use proptest::prelude::*;
use proptest::sample::select;

/// The edges of one table, spelled by wire name as the lifecycle table
/// states them.
type Edges = &'static [(&'static str, &'static str)];

const TASK_EDGES: Edges = &[
    ("DRAFT", "DEFERRED"),
    ("DRAFT", "DROPPED"),
    ("DRAFT", "PLANNED"),
    ("DEFERRED", "DRAFT"),
    ("DEFERRED", "DROPPED"),
    ("PLANNED", "DRAFT"),
    ("PLANNED", "CLAIMED"),
    ("PLANNED", "CANCELLED"),
    ("CLAIMED", "RUNNING"),
    ("CLAIMED", "PLANNED"),
    ("CLAIMED", "CANCELLED"),
    ("RUNNING", "READY_TO_INTEGRATE"),
    ("RUNNING", "FAILED"),
    ("RUNNING", "CANCELLED"),
    ("RUNNING", "PLANNED"),
    ("READY_TO_INTEGRATE", "COMPLETED"),
    ("READY_TO_INTEGRATE", "PLANNED"),
    ("READY_TO_INTEGRATE", "FAILED"),
    ("READY_TO_INTEGRATE", "CANCELLED"),
    ("FAILED", "PLANNED"),
    ("FAILED", "DROPPED"),
];

const RUN_EDGES: Edges = &[
    ("QUEUED", "RUNNING"),
    ("QUEUED", "CANCELLED"),
    ("RUNNING", "SUSPENDED"),
    ("RUNNING", "INTERRUPTED"),
    ("RUNNING", "COMPLETED"),
    ("RUNNING", "FAILED"),
    ("RUNNING", "CANCELLED"),
    ("SUSPENDED", "RUNNING"),
    ("SUSPENDED", "CANCELLED"),
    ("SUSPENDED", "FAILED"),
    ("INTERRUPTED", "RUNNING"),
    ("INTERRUPTED", "FAILED"),
    ("INTERRUPTED", "CANCELLED"),
];

const BATCH_EDGES: Edges = &[
    ("PLANNED", "ACTIVE"),
    ("PLANNED", "CANCELLED"),
    ("ACTIVE", "READY_TO_MERGE"),
    ("ACTIVE", "COMPLETED"),
    ("ACTIVE", "CANCELLED"),
    ("ACTIVE", "FAILED"),
    ("READY_TO_MERGE", "MERGING"),
    ("READY_TO_MERGE", "ACTIVE"),
    ("MERGING", "MERGED_PENDING_RECONCILIATION"),
    ("MERGING", "READY_TO_MERGE"),
    ("MERGING", "FAILED"),
    ("MERGED_PENDING_RECONCILIATION", "COMPLETED"),
    ("MERGED_PENDING_RECONCILIATION", "FAILED"),
];

const MILESTONE_EDGES: Edges = &[
    ("PLANNED", "ACTIVE"),
    ("PLANNED", "CANCELLED"),
    ("ACTIVE", "CANCELLED"),
    ("ACTIVE", "SEALED"),
    ("SEALED", "ACCEPTED"),
    ("ACCEPTED", "RELEASED"),
];

const PLAN_REVISION_EDGES: Edges = &[
    ("DRAFT", "VALIDATED"),
    ("DRAFT", "REJECTED"),
    ("VALIDATED", "APPROVED"),
    ("VALIDATED", "SUPERSEDED"),
    ("APPROVED", "APPLIED"),
    ("APPROVED", "SUPERSEDED"),
    ("APPLIED", "SUPERSEDED"),
];

const QUESTION_EDGES: Edges = &[
    ("CREATED", "WAITING"),
    ("WAITING", "SEALED"),
    ("WAITING", "WITHDRAWN"),
];

const TRACK_EDGES: Edges = &[("ACTIVE", "RETIRED")];

/// The edges a session may type; every other edge is the hub's.
const TASK_SESSION_EDGES: Edges = &[
    ("DRAFT", "PLANNED"),
    ("PLANNED", "DRAFT"),
    ("PLANNED", "CLAIMED"),
    ("CLAIMED", "RUNNING"),
    ("RUNNING", "READY_TO_INTEGRATE"),
    ("DRAFT", "DROPPED"),
    ("DEFERRED", "DROPPED"),
];
const RUN_SESSION_EDGES: Edges = &[
    ("QUEUED", "RUNNING"),
    ("RUNNING", "COMPLETED"),
    ("RUNNING", "FAILED"),
];
const BATCH_SESSION_EDGES: Edges = &[("PLANNED", "ACTIVE")];
const MILESTONE_SESSION_EDGES: Edges = &[("PLANNED", "ACTIVE")];
const TRACK_SESSION_EDGES: Edges = &[("ACTIVE", "RETIRED")];

fn names<S: Lifecycle>() -> Vec<&'static str> {
    S::ALL.iter().map(|status| status.as_str()).collect()
}

/// The edges of a status set, found by asking every ordered pair.
fn table_of<S: Lifecycle>() -> BTreeSet<(&'static str, &'static str)> {
    let mut edges = BTreeSet::new();
    for &from in S::ALL {
        for &to in S::ALL {
            if from.has_edge(to) {
                edges.insert((from.as_str(), to.as_str()));
            }
        }
    }
    edges
}

fn set(edges: Edges) -> BTreeSet<(&'static str, &'static str)> {
    edges.iter().copied().collect()
}

fn listed(edges: Edges, from: &str, to: &str) -> bool {
    edges.contains(&(from, to))
}

/// A context in which both guards pass.
fn passing() -> GuardContext {
    GuardContext {
        track_milestones: Vec::new(),
        plan_revision: Some(PlanRevisionStatus::Applied),
    }
}

fn milestone(text: &str) -> MilestoneKey {
    let Ok(key) = text.parse() else {
        unreachable!("{text} is not a Milestone key");
    };
    key
}

/// Checks one pair of an entity that `domain.transition.apply` moves
/// against its expected table, for the hub, where only the table and the
/// guards decide.
fn hub_case(
    from: EntityStatus,
    from_name: &str,
    to: Status,
    edges: Edges,
) -> Result<(), TestCaseError> {
    let result = check_transition(from, to, Actor::Hub, &passing());
    if listed(edges, from_name, to.as_str()) {
        prop_assert!(
            matches!(result, Ok(TransitionOutcome::Move(_))),
            "{from_name} to {} is an edge, got {result:?}",
            to.as_str()
        );
    } else {
        let refused = result.err();
        prop_assert!(
            matches!(refused, Some(TransitionRefusal::Illegal { .. })),
            "{from_name} to {} is no edge, got {refused:?}",
            to.as_str()
        );
        prop_assert_eq!(
            refused.map(|refusal| refusal.code()),
            Some(ErrorCode::IllegalTransition)
        );
    }
    Ok(())
}

#[test]
fn transition_task_table_equals_the_lifecycle_table() {
    assert_eq!(
        names::<TaskStatus>(),
        [
            "DRAFT",
            "DEFERRED",
            "DROPPED",
            "PLANNED",
            "CLAIMED",
            "RUNNING",
            "READY_TO_INTEGRATE",
            "COMPLETED",
            "CANCELLED",
            "FAILED"
        ]
    );
    assert_eq!(table_of::<TaskStatus>(), set(TASK_EDGES));
}

proptest! {
    // Enough cases that every pair of the largest table, 10 by 21, is
    // drawn with near certainty.
    #![proptest_config(ProptestConfig::with_cases(4096))]

    #[test]
    fn transition_task_table_refuses_every_other_pair(
        from in select(TaskStatus::ALL),
        to in select(Status::ALL),
    ) {
        hub_case(EntityStatus::Task(from), from.as_str(), to, TASK_EDGES)?;
    }

    #[test]
    fn transition_run_table_refuses_every_other_pair(
        from in select(RunStatus::ALL),
        to in select(Status::ALL),
    ) {
        hub_case(EntityStatus::Run(from), from.as_str(), to, RUN_EDGES)?;
    }

    #[test]
    fn transition_batch_table_refuses_every_other_pair(
        from in select(BatchStatus::ALL),
        to in select(Status::ALL),
    ) {
        hub_case(EntityStatus::Batch(from), from.as_str(), to, BATCH_EDGES)?;
    }

    #[test]
    fn transition_other_tables_refuse_every_other_milestone_pair(
        from in select(MilestoneStatus::ALL),
        to in select(Status::ALL),
    ) {
        hub_case(EntityStatus::Milestone(from), from.as_str(), to, MILESTONE_EDGES)?;
    }

    #[test]
    fn transition_other_tables_refuse_every_other_track_pair(
        from in select(TrackStatus::ALL),
        to in select(Status::ALL),
    ) {
        hub_case(EntityStatus::Track(from), from.as_str(), to, TRACK_EDGES)?;
    }

    #[test]
    fn transition_other_tables_refuse_every_other_plan_revision_pair(
        from in select(PlanRevisionStatus::ALL),
        to in select(PlanRevisionStatus::ALL),
    ) {
        let result = from.check_edge(to);
        if listed(PLAN_REVISION_EDGES, from.as_str(), to.as_str()) {
            prop_assert_eq!(result, Ok(()));
        } else {
            prop_assert_eq!(result.map_err(|refusal| refusal.code()), Err(ErrorCode::IllegalTransition));
        }
    }

    #[test]
    fn transition_other_tables_refuse_every_other_question_pair(
        from in select(QuestionStatus::ALL),
        to in select(QuestionStatus::ALL),
    ) {
        let result = from.check_edge(to);
        if listed(QUESTION_EDGES, from.as_str(), to.as_str()) {
            prop_assert_eq!(result, Ok(()));
        } else {
            prop_assert_eq!(result.map_err(|refusal| refusal.code()), Err(ErrorCode::IllegalTransition));
        }
    }
}

#[test]
fn transition_run_table_equals_the_lifecycle_table() {
    assert_eq!(
        names::<RunStatus>(),
        [
            "QUEUED",
            "RUNNING",
            "SUSPENDED",
            "INTERRUPTED",
            "COMPLETED",
            "FAILED",
            "CANCELLED"
        ]
    );
    assert_eq!(table_of::<RunStatus>(), set(RUN_EDGES));
}

#[test]
fn transition_run_table_refuses_an_eighth_status() {
    for value in ["PAUSED", "paused", "Running", "", "QUEUED "] {
        let json = serde_json::to_string(value).unwrap();
        assert!(
            serde_json::from_str::<RunStatus>(&json).is_err(),
            "{value:?} parsed as a Run status"
        );
    }
    assert!(serde_json::from_str::<Status>(r#""PAUSED""#).is_err());
    let request = r#"{"entity": {"kind": "run", "key": "RUN-00000001"}, "to": "PAUSED", "reason": null, "expected_revision": 1, "idempotency_key": "k1"}"#;
    assert!(serde_json::from_str::<TransitionRequest>(request).is_err());
    for &status in RunStatus::ALL {
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, format!("\"{}\"", status.as_str()));
        assert_eq!(serde_json::from_str::<RunStatus>(&json).unwrap(), status);
    }
}

#[test]
fn transition_batch_table_equals_the_lifecycle_table() {
    assert_eq!(
        names::<BatchStatus>(),
        [
            "PLANNED",
            "ACTIVE",
            "READY_TO_MERGE",
            "MERGING",
            "MERGED_PENDING_RECONCILIATION",
            "COMPLETED",
            "CANCELLED",
            "FAILED"
        ]
    );
    assert_eq!(table_of::<BatchStatus>(), set(BATCH_EDGES));
}

#[test]
fn transition_other_tables_equal_the_lifecycle_tables() {
    assert_eq!(
        names::<MilestoneStatus>(),
        [
            "PLANNED",
            "ACTIVE",
            "SEALED",
            "ACCEPTED",
            "RELEASED",
            "CANCELLED"
        ]
    );
    assert_eq!(table_of::<MilestoneStatus>(), set(MILESTONE_EDGES));
    assert_eq!(
        names::<PlanRevisionStatus>(),
        [
            "DRAFT",
            "VALIDATED",
            "APPROVED",
            "APPLIED",
            "REJECTED",
            "SUPERSEDED"
        ]
    );
    assert_eq!(table_of::<PlanRevisionStatus>(), set(PLAN_REVISION_EDGES));
    assert_eq!(
        names::<QuestionStatus>(),
        ["CREATED", "WAITING", "SEALED", "WITHDRAWN"]
    );
    assert_eq!(table_of::<QuestionStatus>(), set(QUESTION_EDGES));
    assert_eq!(names::<TrackStatus>(), ["ACTIVE", "RETIRED"]);
    assert_eq!(table_of::<TrackStatus>(), set(TRACK_EDGES));
}

#[test]
fn transition_other_tables_refuse_removed_milestone_statuses() {
    for value in ["ACCEPTANCE_REVIEW", "COMPLETED", "SETTLED", "ABANDONED"] {
        let json = serde_json::to_string(value).unwrap();
        assert!(
            serde_json::from_str::<MilestoneStatus>(&json).is_err(),
            "{value} parsed as a Milestone status"
        );
    }
    // COMPLETED is a status of other entities, so a request may name it, but
    // a Milestone has no edge to it.
    let refused = check_transition(
        EntityStatus::Milestone(MilestoneStatus::Active),
        Status::Completed,
        Actor::Hub,
        &passing(),
    )
    .unwrap_err();
    assert_eq!(refused.code(), ErrorCode::IllegalTransition);
}

#[test]
fn transition_other_tables_leave_sealed_questions_final() {
    for &to in QuestionStatus::ALL {
        assert_eq!(
            QuestionStatus::Sealed.check_edge(to).unwrap_err().code(),
            ErrorCode::IllegalTransition
        );
    }
}

/// Checks every pair of one entity for a session: a session edge moves, any
/// other edge is refused naming a hub step, and a pair with no edge is
/// illegal. Returns the hub step of each hub-only edge.
fn session_cases<S: Lifecycle>(
    wrap: fn(S) -> EntityStatus,
    edges: Edges,
    session: Edges,
) -> Vec<((&'static str, &'static str), HubStep)> {
    let mut hub_steps = Vec::new();
    for &from in S::ALL {
        for &to in Status::ALL {
            let pair = (from.as_str(), to.as_str());
            let result = check_transition(wrap(from), to, Actor::Session, &passing());
            if listed(session, pair.0, pair.1) {
                assert!(
                    matches!(result, Ok(TransitionOutcome::Move(_))),
                    "{pair:?} is a session edge, got {result:?}"
                );
            } else if listed(edges, pair.0, pair.1) {
                let Err(refusal @ TransitionRefusal::HubOnly { step, .. }) = result else {
                    unreachable!("{pair:?} is hub-only, got {result:?}");
                };
                assert_eq!(refusal.code(), ErrorCode::TransitionGuardFailed, "{pair:?}");
                assert_eq!(refusal.guard(), Some(step.name()));
                hub_steps.push((pair, step));
            } else {
                assert!(
                    matches!(&result, Err(refusal) if refusal.code() == ErrorCode::IllegalTransition),
                    "{pair:?} is no edge, got {result:?}"
                );
            }
        }
    }
    hub_steps
}

#[test]
fn transition_actor_guards_let_a_session_type_only_its_edges() {
    let task = session_cases(EntityStatus::Task, TASK_EDGES, TASK_SESSION_EDGES);
    assert_eq!(task.len(), TASK_EDGES.len() - TASK_SESSION_EDGES.len());
    assert!(task.contains(&(("FAILED", "PLANNED"), HubStep::FixLoop)));
    assert!(task.contains(&(("FAILED", "DROPPED"), HubStep::OperatorAnswer)));
    assert!(task.contains(&(("READY_TO_INTEGRATE", "COMPLETED"), HubStep::BatchLoop)));

    let run = session_cases(EntityStatus::Run, RUN_EDGES, RUN_SESSION_EDGES);
    assert_eq!(run.len(), RUN_EDGES.len() - RUN_SESSION_EDGES.len());
    assert!(run.contains(&(("QUEUED", "CANCELLED"), HubStep::RunControl)));
    assert!(run.contains(&(("INTERRUPTED", "RUNNING"), HubStep::Recovery)));

    let batch = session_cases(EntityStatus::Batch, BATCH_EDGES, BATCH_SESSION_EDGES);
    assert_eq!(batch.len(), BATCH_EDGES.len() - BATCH_SESSION_EDGES.len());
    assert!(batch.contains(&(("ACTIVE", "COMPLETED"), HubStep::BatchLoop)));

    let track = session_cases(EntityStatus::Track, TRACK_EDGES, TRACK_SESSION_EDGES);
    assert!(track.is_empty());
}

#[test]
fn transitions_refuse_a_session_that_completes_an_active_batch() {
    let asked = |actor| {
        check_transition(
            EntityStatus::Batch(BatchStatus::Active),
            Status::Completed,
            actor,
            &passing(),
        )
    };
    let moved = TransitionOutcome::Move(EntityStatus::Batch(BatchStatus::Completed));
    assert_eq!(asked(Actor::Hub), Ok(moved));
    let refused = asked(Actor::Session).err();
    assert_eq!(
        refused.as_ref().and_then(TransitionRefusal::guard),
        Some("batch_loop")
    );
    assert_eq!(
        refused.map(|refusal| refusal.code()),
        Some(ErrorCode::TransitionGuardFailed)
    );
}

#[test]
fn transition_actor_guards_turn_a_milestone_cancel_into_a_question() {
    // ACTIVE to CANCELLED moves nothing for a session: it files the cancel
    // question, so it is left out of the expected hub-only edges here.
    let edges: Edges = &[
        ("PLANNED", "ACTIVE"),
        ("PLANNED", "CANCELLED"),
        ("ACTIVE", "SEALED"),
        ("SEALED", "ACCEPTED"),
        ("ACCEPTED", "RELEASED"),
    ];
    let cancel = check_transition(
        EntityStatus::Milestone(MilestoneStatus::Active),
        Status::Cancelled,
        Actor::Session,
        &passing(),
    );
    assert_eq!(cancel, Ok(TransitionOutcome::FileCancelQuestion));

    let mut hub_steps = Vec::new();
    for &from in MilestoneStatus::ALL {
        for &to in Status::ALL {
            if from == MilestoneStatus::Active && to == Status::Cancelled {
                continue;
            }
            let pair = (from.as_str(), to.as_str());
            let result = check_transition(
                EntityStatus::Milestone(from),
                to,
                Actor::Session,
                &passing(),
            );
            if listed(MILESTONE_SESSION_EDGES, pair.0, pair.1) {
                assert!(matches!(result, Ok(TransitionOutcome::Move(_))), "{pair:?}");
            } else if listed(edges, pair.0, pair.1) {
                let refusal = result.unwrap_err();
                assert_eq!(refusal.code(), ErrorCode::TransitionGuardFailed, "{pair:?}");
                let TransitionRefusal::HubOnly { step, .. } = refusal else {
                    unreachable!("{pair:?} refused with {refusal:?}, not as hub-only");
                };
                hub_steps.push((pair, step));
            } else {
                assert_eq!(result.unwrap_err().code(), ErrorCode::IllegalTransition);
            }
        }
    }
    // PLANNED to CANCELLED is refused naming the plan question.
    assert!(hub_steps.contains(&(("PLANNED", "CANCELLED"), HubStep::PlanQuestion)));
    assert_eq!(hub_steps.len(), 4);

    let hub_cancel = check_transition(
        EntityStatus::Milestone(MilestoneStatus::Active),
        Status::Cancelled,
        Actor::Hub,
        &passing(),
    );
    assert_eq!(
        hub_cancel,
        Ok(TransitionOutcome::Move(EntityStatus::Milestone(
            MilestoneStatus::Cancelled
        )))
    );
}

#[test]
fn transition_actor_guards_keep_a_track_with_open_milestones() {
    let retire = |context: &GuardContext, actor| {
        check_transition(
            EntityStatus::Track(TrackStatus::Active),
            Status::Retired,
            actor,
            context,
        )
    };
    let open = GuardContext {
        track_milestones: vec![
            (milestone("MLS-0001"), MilestoneStatus::Released),
            (milestone("MLS-0002"), MilestoneStatus::Active),
            (milestone("MLS-0003"), MilestoneStatus::Planned),
            (milestone("MLS-0004"), MilestoneStatus::Cancelled),
        ],
        plan_revision: None,
    };
    for actor in [Actor::Session, Actor::Hub] {
        let refusal = retire(&open, actor).unwrap_err();
        assert_eq!(
            refusal,
            TransitionRefusal::MilestonesOpen {
                milestones: vec![milestone("MLS-0002"), milestone("MLS-0003")]
            }
        );
        assert_eq!(refusal.code(), ErrorCode::TransitionGuardFailed);
        assert_eq!(refusal.guard(), Some("no_open_milestones"));
    }

    let one_open = GuardContext {
        track_milestones: vec![(milestone("MLS-0005"), MilestoneStatus::Planned)],
        plan_revision: None,
    };
    assert!(matches!(
        retire(&one_open, Actor::Session),
        Err(TransitionRefusal::MilestonesOpen { .. })
    ));

    let closed = GuardContext {
        track_milestones: vec![
            (milestone("MLS-0001"), MilestoneStatus::Sealed),
            (milestone("MLS-0004"), MilestoneStatus::Cancelled),
        ],
        plan_revision: None,
    };
    let moved = Ok(TransitionOutcome::Move(EntityStatus::Track(
        TrackStatus::Retired,
    )));
    assert_eq!(retire(&closed, Actor::Session), moved);
    assert_eq!(retire(&GuardContext::default(), Actor::Session), moved);
}

#[test]
fn transition_actor_guards_activate_a_milestone_only_once_its_plan_is_applied() {
    let activate = |plan_revision, actor| {
        check_transition(
            EntityStatus::Milestone(MilestoneStatus::Planned),
            Status::Active,
            actor,
            &GuardContext {
                track_milestones: Vec::new(),
                plan_revision,
            },
        )
    };
    for actor in [Actor::Session, Actor::Hub] {
        for &status in PlanRevisionStatus::ALL {
            if status == PlanRevisionStatus::Applied {
                continue;
            }
            let refusal = activate(Some(status), actor).unwrap_err();
            assert_eq!(
                refusal,
                TransitionRefusal::PlanRevisionNotApplied {
                    status: Some(status)
                }
            );
            assert_eq!(refusal.code(), ErrorCode::TransitionGuardFailed);
            assert_eq!(refusal.guard(), Some("plan_revision_applied"));
        }
        assert_eq!(
            activate(None, actor),
            Err(TransitionRefusal::PlanRevisionNotApplied { status: None })
        );
        assert_eq!(
            activate(Some(PlanRevisionStatus::Applied), actor),
            Ok(TransitionOutcome::Move(EntityStatus::Milestone(
                MilestoneStatus::Active
            )))
        );
    }
}

const REQUEST: &str = r#"{
    "cwd": "/repo",
    "entity": {"kind": "task", "key": "ABC-0001"},
    "to": "CLAIMED",
    "reason": "picked up",
    "expected_revision": 7,
    "idempotency_key": "claim-1"
}"#;

#[test]
fn transition_request_shape_has_exactly_the_contract_fields() {
    let request: TransitionRequest = serde_json::from_str(REQUEST).unwrap();
    assert_eq!(
        request,
        TransitionRequest {
            cwd: "/repo".into(),
            entity: EntityRef::Task("ABC-0001".parse().unwrap()),
            to: Status::Claimed,
            reason: Some("picked up".to_owned()),
            expected_revision: 7,
            idempotency_key: "claim-1".to_owned(),
        }
    );
    let value = serde_json::to_value(&request).unwrap();
    let fields: BTreeSet<&str> = value
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    // The contract fields and `cwd`, the repository selector.
    assert_eq!(
        fields,
        BTreeSet::from([
            "cwd",
            "entity",
            "expected_revision",
            "idempotency_key",
            "reason",
            "to"
        ])
    );
    let back: TransitionRequest = serde_json::from_value(value).unwrap();
    assert_eq!(back, request);

    let no_reason = r#"{"cwd": "/repo", "entity": {"kind": "run", "key": "RUN-00000001"}, "to": "RUNNING", "expected_revision": 0, "idempotency_key": "k"}"#;
    let parsed: TransitionRequest = serde_json::from_str(no_reason).unwrap();
    assert_eq!(parsed.reason, None);
    assert_eq!(parsed.expected_revision, 0);

    let max = format!(
        r#"{{"cwd": "/repo", "entity": {{"kind": "track", "key": "TRK-CORE"}}, "to": "RETIRED", "expected_revision": {}, "idempotency_key": "k"}}"#,
        u64::MAX
    );
    assert_eq!(
        serde_json::from_str::<TransitionRequest>(&max)
            .unwrap()
            .expected_revision,
        u64::MAX
    );
}

#[test]
fn transition_request_shape_names_each_entity_kind() {
    for (kind, key, entity) in [
        (
            "track",
            "TRK-CORE",
            EntityRef::Track("TRK-CORE".parse().unwrap()),
        ),
        (
            "milestone",
            "MLS-0001",
            EntityRef::Milestone("MLS-0001".parse().unwrap()),
        ),
        (
            "batch",
            "BAT-0001",
            EntityRef::Batch("BAT-0001".parse().unwrap()),
        ),
        (
            "task",
            "MLS-0001",
            EntityRef::Task("MLS-0001".parse().unwrap()),
        ),
        (
            "run",
            "RUN-00000001",
            EntityRef::Run("RUN-00000001".parse().unwrap()),
        ),
    ] {
        let json = format!(r#"{{"kind": "{kind}", "key": "{key}"}}"#);
        assert_eq!(serde_json::from_str::<EntityRef>(&json).unwrap(), entity);
    }
}

#[test]
fn transition_request_shape_refuses_an_unknown_or_missing_field() {
    let mut extra: serde_json::Value = serde_json::from_str(REQUEST).unwrap();
    extra
        .as_object_mut()
        .unwrap()
        .insert("actor".to_owned(), "OP-0001".into());
    let error = serde_json::from_value::<TransitionRequest>(extra).unwrap_err();
    assert!(error.to_string().contains("unknown field"), "{error}");

    for field in ["entity", "to", "expected_revision", "idempotency_key"] {
        let mut missing: serde_json::Value = serde_json::from_str(REQUEST).unwrap();
        missing.as_object_mut().unwrap().remove(field);
        assert!(
            serde_json::from_value::<TransitionRequest>(missing).is_err(),
            "a request without {field} parsed"
        );
    }

    for entity in [
        r#"{"kind": "task", "key": "ABC-0001", "urn": "x"}"#,
        r#"{"kind": "plan_revision", "key": "PRV-0001"}"#,
        r#"{"kind": "task", "key": "ABC-1"}"#,
        r#"{"kind": "run", "key": "RUN-0001"}"#,
        r#""ABC-0001""#,
    ] {
        assert!(
            serde_json::from_str::<EntityRef>(entity).is_err(),
            "{entity} parsed as an entity reference"
        );
    }

    for revision in ["-1", "1.5", r#""7""#] {
        let request = REQUEST.replace("7,", &format!("{revision},"));
        assert!(
            serde_json::from_str::<TransitionRequest>(&request).is_err(),
            "expected_revision {revision} parsed"
        );
    }
}

#[test]
fn transition_request_shape_refuses_a_foreign_status_as_illegal() {
    let request: TransitionRequest =
        serde_json::from_str(&REQUEST.replace("CLAIMED", "MERGING")).unwrap();
    assert_eq!(request.to, Status::Merging);
    for actor in [Actor::Session, Actor::Hub] {
        let refusal = check_transition(
            EntityStatus::Task(TaskStatus::Planned),
            request.to,
            actor,
            &passing(),
        )
        .unwrap_err();
        assert!(matches!(refusal, TransitionRefusal::Illegal { .. }));
        assert_eq!(refusal.code(), ErrorCode::IllegalTransition);
        assert_eq!(refusal.guard(), None);
    }
}

#[test]
fn transition_request_shape_reaches_every_status_of_the_five_entities() {
    let mut reachable = BTreeSet::new();
    reachable.extend(names::<TrackStatus>());
    reachable.extend(names::<MilestoneStatus>());
    reachable.extend(names::<BatchStatus>());
    reachable.extend(names::<TaskStatus>());
    reachable.extend(names::<RunStatus>());
    let to: BTreeSet<&str> = Status::ALL.iter().map(|status| status.as_str()).collect();
    assert_eq!(to, reachable);
    for &status in Status::ALL {
        let json = serde_json::to_string(&status).unwrap();
        assert_eq!(json, format!("\"{}\"", status.as_str()));
        assert_eq!(serde_json::from_str::<Status>(&json).unwrap(), status);
    }
}
