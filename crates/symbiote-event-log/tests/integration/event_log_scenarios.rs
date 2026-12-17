//! Executable integration scenarios bound 1:1 to `spec/features/event-log.feature`.

#![forbid(unsafe_code)]

use std::error::Error;

use symbiote_event_log::{
    CausalDepth, CausalRecord, DiagnosticTimestamp, EventCapacity, EventId, EventLog, Proposal,
    Refusal,
};

type TestResult = Result<(), Box<dyn Error>>;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ScenarioFact {
    label: String,
    causes: Vec<EventId>,
}

impl ScenarioFact {
    fn root(label: &str) -> Self {
        Self { label: label.to_owned(), causes: Vec::new() }
    }

    fn with_causes(label: &str, causes: Vec<EventId>) -> Self {
        Self { label: label.to_owned(), causes }
    }
}

impl CausalRecord for ScenarioFact {
    fn causes(&self) -> &[EventId] {
        &self.causes
    }
}

fn accept_all<E>() -> impl FnOnce(&EventLog<E>, &E) -> Result<(), &'static str> {
    |_log, _payload| Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-01`).
#[test]
fn el_01_admit_fresh_root_proposal_with_causal_depth_zero() -> TestResult {
    let mut log = EventLog::<ScenarioFact>::new();
    let id = EventId::try_new(1, 1)?;

    let accepted = log.admit(Proposal::new(id, ScenarioFact::root("root")), accept_all())?;

    assert_eq!(accepted.id(), id);
    assert_eq!(accepted.depth(), CausalDepth::ZERO);
    assert_eq!(accepted.payload().label, "root");
    assert!(log.contains_accepted(id));
    assert!(!log.contains_rejected(id));
    assert_eq!(log.causal_depth(id), Some(CausalDepth::ZERO));
    assert_eq!(log.get(id), Some(&accepted));
    assert_eq!(log.len(), 1);
    Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-02`).
#[test]
fn el_02_refuse_missing_cause_and_consume_event_id() -> TestResult {
    let mut log = EventLog::<ScenarioFact>::new();
    let id = EventId::try_new(1, 1)?;
    let missing = EventId::try_new(2, 1)?;

    let refusal = log
        .admit(Proposal::new(id, ScenarioFact::with_causes("orphan", vec![missing])), accept_all());

    assert_eq!(refusal, Err(Refusal::MissingCause(missing)));
    assert!(log.is_empty());
    assert!(!log.contains_accepted(id));
    assert!(log.contains_rejected(id));

    let retry = log.admit(Proposal::new(id, ScenarioFact::root("retry")), accept_all());
    assert_eq!(retry, Err(Refusal::RepeatedRejectedId(id)));
    assert!(log.is_empty());
    assert!(log.contains_rejected(id));
    Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-03`).
#[test]
fn el_03_enforce_same_producer_causal_monotonicity_directly_and_transitively() -> TestResult {
    let mut log = EventLog::<ScenarioFact>::new();
    let p1_5 = EventId::try_new(1, 5)?;
    let p2_1 = EventId::try_new(2, 1)?;
    let p1_4 = EventId::try_new(1, 4)?;
    let p1_3 = EventId::try_new(1, 3)?;

    drop(log.admit(Proposal::new(p1_5, ScenarioFact::root("root")), accept_all())?);
    drop(log.admit(
        Proposal::new(p2_1, ScenarioFact::with_causes("child", vec![p1_5])),
        accept_all(),
    )?);

    let direct = log
        .admit(Proposal::new(p1_4, ScenarioFact::with_causes("direct", vec![p1_5])), accept_all());
    assert_eq!(direct, Err(Refusal::NonMonotonicProducerCause { proposed: p1_4, cause: p1_5 }));
    assert!(log.contains_rejected(p1_4));
    assert!(!log.contains_accepted(p1_4));

    let transitive = log.admit(
        Proposal::new(p1_3, ScenarioFact::with_causes("transitive", vec![p2_1])),
        accept_all(),
    );
    assert_eq!(transitive, Err(Refusal::NonMonotonicProducerCause { proposed: p1_3, cause: p1_5 }));
    assert!(log.contains_rejected(p1_3));
    assert!(!log.contains_accepted(p1_3));
    Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-04`).
#[test]
fn el_04_refuse_repeated_accepted_id_without_marking_rejected_and_skip_persist() -> TestResult {
    let mut log = EventLog::<ScenarioFact>::new();
    let accepted_id = EventId::try_new(1, 1)?;
    let rejected_id = EventId::try_new(2, 1)?;
    let missing_cause = EventId::try_new(9, 1)?;

    drop(log.admit(Proposal::new(accepted_id, ScenarioFact::root("first")), accept_all())?);

    let repeated =
        log.admit(Proposal::new(accepted_id, ScenarioFact::root("second")), accept_all());
    assert_eq!(repeated, Err(Refusal::RepeatedAcceptedId(accepted_id)));
    assert!(log.contains_accepted(accepted_id));
    assert!(!log.contains_rejected(accepted_id));

    let missing_refusal = log.admit(
        Proposal::new(rejected_id, ScenarioFact::with_causes("bad", vec![missing_cause])),
        accept_all(),
    );
    assert_eq!(missing_refusal, Err(Refusal::MissingCause(missing_cause)));
    assert!(log.contains_rejected(rejected_id));

    let mut persist_calls = 0usize;
    let dup_accepted = log.admit_with_persist(
        Proposal::new(accepted_id, ScenarioFact::root("dup-accepted")),
        accept_all(),
        |_decision| {
            persist_calls += 1;
            Ok::<(), &'static str>(())
        },
    )?;
    assert_eq!(dup_accepted, Err(Refusal::RepeatedAcceptedId(accepted_id)));
    assert_eq!(persist_calls, 0);
    assert!(!log.contains_rejected(accepted_id));

    let dup_rejected = log.admit_with_persist(
        Proposal::new(rejected_id, ScenarioFact::root("dup-rejected")),
        accept_all(),
        |_decision| {
            persist_calls += 1;
            Ok::<(), &'static str>(())
        },
    )?;
    assert_eq!(dup_rejected, Err(Refusal::RepeatedRejectedId(rejected_id)));
    assert_eq!(persist_calls, 0);
    Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-05`).
#[test]
fn el_05_refuse_domain_check_failure_and_consume_event_id() -> TestResult {
    let mut log = EventLog::<ScenarioFact>::new();
    let id = EventId::try_new(1, 1)?;

    let refusal = log.admit(Proposal::new(id, ScenarioFact::root("blocked")), |_log, payload| {
        if payload.label == "blocked" { Err("domain violation") } else { Ok(()) }
    });

    assert_eq!(refusal, Err(Refusal::DomainRejected("domain violation")));
    assert!(log.is_empty());
    assert!(!log.contains_accepted(id));
    assert!(log.contains_rejected(id));

    let retry = log.admit(Proposal::new(id, ScenarioFact::root("allowed")), accept_all());
    assert_eq!(retry, Err(Refusal::RepeatedRejectedId(id)));
    Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-06`).
#[test]
fn el_06_strip_diagnostic_timestamp_before_minting_accepted() -> TestResult {
    let id = EventId::try_new(1, 1)?;
    let mut log_a = EventLog::<ScenarioFact>::new();
    let mut log_b = EventLog::<ScenarioFact>::new();

    let accepted_a = log_a.admit(
        Proposal::with_diagnostic(id, ScenarioFact::root("same"), DiagnosticTimestamp::new(100)),
        accept_all(),
    )?;
    let accepted_b = log_b.admit(
        Proposal::with_diagnostic(
            id,
            ScenarioFact::root("same"),
            DiagnosticTimestamp::new(999_999_999),
        ),
        accept_all(),
    )?;

    assert_eq!(accepted_a, accepted_b);
    assert_eq!(log_a, log_b);
    Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-07`).
#[test]
fn el_07_enforce_event_capacity_and_maximum_causal_depth() -> TestResult {
    let mut capped = EventLog::<ScenarioFact>::with_max_events(EventCapacity::const_new::<1>());
    let e1 = EventId::try_new(1, 1)?;
    let e2 = EventId::try_new(1, 2)?;

    drop(capped.admit(Proposal::new(e1, ScenarioFact::root("one")), accept_all())?);
    let cap_refusal = capped.admit(Proposal::new(e2, ScenarioFact::root("two")), accept_all());

    assert_eq!(cap_refusal, Err(Refusal::CapacityExceeded));
    assert_eq!(capped.len(), 1);
    assert!(capped.contains_rejected(e2));

    let mut deep = EventLog::<ScenarioFact>::new();
    let mut prev = EventId::try_new(1, 1)?;
    let first = deep.admit(Proposal::new(prev, ScenarioFact::root("")), accept_all())?;
    assert_eq!(first.depth(), CausalDepth::ZERO);

    for seq in 2u64..=65_536 {
        let next = EventId::try_new(1, seq)?;
        let accepted = deep
            .admit(Proposal::new(next, ScenarioFact::with_causes("", vec![prev])), accept_all())?;
        assert_eq!(accepted.depth().as_u32(), u32::try_from(seq - 1)?);
        prev = next;
    }
    assert_eq!(deep.causal_depth(prev), Some(CausalDepth::MAX));

    let too_deep = EventId::try_new(1, 65_537)?;
    let depth_refusal = deep
        .admit(Proposal::new(too_deep, ScenarioFact::with_causes("", vec![prev])), accept_all());
    assert_eq!(depth_refusal, Err(Refusal::CapacityExceeded));
    assert!(deep.contains_rejected(too_deep));
    Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-08`).
#[test]
fn el_08_preserve_earlier_causal_depths_when_appending_new_events() -> TestResult {
    let mut log = EventLog::<ScenarioFact>::new();
    let e1_1 = EventId::try_new(1, 1)?;
    let e2_1 = EventId::try_new(2, 1)?;
    let e1_2 = EventId::try_new(1, 2)?;

    let a1 = log.admit(Proposal::new(e1_1, ScenarioFact::root("root")), accept_all())?;
    let a2 = log
        .admit(Proposal::new(e2_1, ScenarioFact::with_causes("child", vec![e1_1])), accept_all())?;
    assert_eq!(a1.depth(), CausalDepth::ZERO);
    assert_eq!(a2.depth(), CausalDepth::try_new(1)?);

    let a3 = log.admit(
        Proposal::new(e1_2, ScenarioFact::with_causes("grandchild", vec![e2_1])),
        accept_all(),
    )?;

    assert_eq!(log.causal_depth(e1_1), Some(CausalDepth::ZERO));
    assert_eq!(log.causal_depth(e2_1), Some(CausalDepth::try_new(1)?));
    assert_eq!(a3.depth(), CausalDepth::try_new(2)?);
    assert_eq!(log.causal_depth(e1_2), Some(CausalDepth::try_new(2)?));
    Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-09`).
#[test]
fn el_09_validate_causal_linearizations_and_view_independent_depth() -> TestResult {
    let mut log = EventLog::<ScenarioFact>::new();
    let e1_1 = EventId::try_new(1, 1)?;
    let e2_1 = EventId::try_new(2, 1)?;
    let e3_1 = EventId::try_new(3, 1)?;
    let e4_1 = EventId::try_new(4, 1)?;
    let unknown = EventId::try_new(9, 1)?;

    drop(log.admit(Proposal::new(e1_1, ScenarioFact::root("root")), accept_all())?);
    drop(
        log.admit(
            Proposal::new(e2_1, ScenarioFact::with_causes("left", vec![e1_1])),
            accept_all(),
        )?,
    );
    drop(log.admit(
        Proposal::new(e3_1, ScenarioFact::with_causes("right", vec![e1_1])),
        accept_all(),
    )?);
    drop(log.admit(
        Proposal::new(e4_1, ScenarioFact::with_causes("join", vec![e2_1, e3_1])),
        accept_all(),
    )?);

    assert!(log.is_valid_causal_order(&[e1_1, e2_1, e3_1, e4_1]));
    assert!(log.is_valid_causal_order(&[e1_1, e3_1, e2_1, e4_1]));

    assert!(!log.is_valid_causal_order(&[e1_1, e2_1, e3_1]));
    assert!(!log.is_valid_causal_order(&[e1_1, e2_1, e3_1, unknown]));
    assert!(!log.is_valid_causal_order(&[e1_1, e2_1, e2_1, e4_1]));
    assert!(!log.is_valid_causal_order(&[e2_1, e1_1, e3_1, e4_1]));
    assert!(!log.is_valid_causal_order(&[e1_1, e2_1, e4_1, e3_1]));

    let mut replayed = EventLog::<ScenarioFact>::new();
    for id in [e1_1, e3_1, e2_1, e4_1] {
        let fact = log.get(id).ok_or("expected accepted fact in source log")?;
        drop(replayed.admit(Proposal::new(id, fact.payload().clone()), accept_all())?);
    }
    for id in [e1_1, e2_1, e3_1, e4_1] {
        assert_eq!(replayed.causal_depth(id), log.causal_depth(id));
    }
    Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-10`).
#[test]
fn el_10_restore_accepted_facts_through_verified_replay_loading() -> TestResult {
    let mut log = EventLog::<ScenarioFact>::new();
    let e1_1 = EventId::try_new(1, 1)?;
    let e2_1 = EventId::try_new(2, 1)?;
    let bad_id = EventId::try_new(3, 1)?;
    let missing = EventId::try_new(9, 1)?;

    let root = log.restore_accepted(e1_1, ScenarioFact::root("root"))?;
    let child = log.restore_accepted(e2_1, ScenarioFact::with_causes("child", vec![e1_1]))?;

    assert_eq!(root.id(), e1_1);
    assert_eq!(root.depth(), CausalDepth::ZERO);
    assert_eq!(child.id(), e2_1);
    assert_eq!(child.depth(), CausalDepth::try_new(1)?);

    let refusal = log.restore_accepted(bad_id, ScenarioFact::with_causes("corrupt", vec![missing]));
    assert_eq!(refusal, Err(Refusal::MissingCause(missing)));
    assert!(log.contains_rejected(bad_id));
    assert!(!log.contains_accepted(bad_id));
    Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-11`).
#[test]
fn el_11_record_rejected_event_ids_during_recovery_preserving_disjointness() -> TestResult {
    let mut log = EventLog::<ScenarioFact>::new();
    let accepted_id = EventId::try_new(1, 1)?;
    let rejected_id = EventId::try_new(2, 1)?;

    drop(log.admit(Proposal::new(accepted_id, ScenarioFact::root("root")), accept_all())?);

    log.record_rejected(rejected_id)?;
    log.record_rejected(rejected_id)?;
    assert!(log.contains_rejected(rejected_id));
    assert!(!log.contains_accepted(rejected_id));

    let reuse = log.admit(Proposal::new(rejected_id, ScenarioFact::root("late")), accept_all());
    assert_eq!(reuse, Err(Refusal::RepeatedRejectedId(rejected_id)));

    let conflict = log.record_rejected(accepted_id);
    assert_eq!(conflict, Err(Refusal::RepeatedAcceptedId(accepted_id)));
    assert!(!log.contains_rejected(accepted_id));
    Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-12`).
#[test]
fn el_12_snapshot_accepted_and_rejected_event_ids_for_recovery() -> TestResult {
    let mut source = EventLog::<ScenarioFact>::new();
    let e1_1 = EventId::try_new(1, 1)?;
    let e2_1 = EventId::try_new(2, 1)?;
    let e3_1 = EventId::try_new(3, 1)?;
    let missing = EventId::try_new(9, 1)?;

    drop(source.admit(Proposal::new(e1_1, ScenarioFact::root("one")), accept_all())?);
    drop(
        source.admit(
            Proposal::new(e2_1, ScenarioFact::with_causes("two", vec![e1_1])),
            accept_all(),
        )?,
    );
    let refusal = source
        .admit(Proposal::new(e3_1, ScenarioFact::with_causes("bad", vec![missing])), accept_all());
    assert_eq!(refusal, Err(Refusal::MissingCause(missing)));

    let snapshot = source.snapshot_ids();
    assert_eq!(snapshot.accepted(), &[e1_1, e2_1]);
    assert_eq!(snapshot.rejected().len(), 1);
    assert!(snapshot.rejected().contains(&e3_1));

    let mut recovered = EventLog::<ScenarioFact>::new();
    for fact in source.accepted() {
        drop(recovered.restore_accepted(fact.id(), fact.payload().clone())?);
    }
    for &rejected_id in snapshot.rejected() {
        recovered.record_rejected(rejected_id)?;
    }

    assert_eq!(recovered.snapshot_ids(), snapshot);
    assert_eq!(recovered, source);
    Ok(())
}

/// Bound to `spec/features/event-log.feature` (`@EL-13`).
#[test]
fn el_13_bound_rejected_event_id_set_growth_after_capacity_reached() -> TestResult {
    let mut log = EventLog::<ScenarioFact>::with_max_events(EventCapacity::const_new::<2>());
    let e1_1 = EventId::try_new(1, 1)?;
    let e1_2 = EventId::try_new(1, 2)?;
    let e2_1 = EventId::try_new(2, 1)?;
    let e2_2 = EventId::try_new(2, 2)?;
    let e2_3 = EventId::try_new(2, 3)?;
    let e2_4 = EventId::try_new(2, 4)?;

    drop(log.admit(Proposal::new(e1_1, ScenarioFact::root("a")), accept_all())?);
    drop(log.admit(Proposal::new(e1_2, ScenarioFact::root("b")), accept_all())?);

    let mut persist_calls = 0usize;
    for overflow_id in [e2_1, e2_2, e2_3, e2_4] {
        let outcome = log.admit_with_persist(
            Proposal::new(overflow_id, ScenarioFact::root("overflow")),
            accept_all(),
            |decision| {
                assert!(decision.is_err());
                persist_calls += 1;
                Ok::<(), &'static str>(())
            },
        )?;
        assert_eq!(outcome, Err(Refusal::CapacityExceeded));
    }

    assert_eq!(persist_calls, 2);
    assert_eq!(log.rejected().len(), log.max_rejected().as_usize());
    assert!(log.contains_rejected(e2_1));
    assert!(log.contains_rejected(e2_2));
    assert!(!log.contains_rejected(e2_3));
    assert!(!log.contains_rejected(e2_4));

    assert_eq!(log.record_rejected(e2_1), Ok(()));
    assert_eq!(log.record_rejected(e2_2), Ok(()));
    assert_eq!(log.record_rejected(e2_3), Err(Refusal::CapacityExceeded));
    assert_eq!(log.rejected().len(), log.max_rejected().as_usize());
    Ok(())
}
