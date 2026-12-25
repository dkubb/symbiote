//! Behavioral and property tests bound to `spec/features/event-log.feature`.

use proptest::prelude::*;
use symbiote_event_log::{
    Accepted, CausalDepth, CausalRecord, DEFAULT_MAX_EVENTS, DiagnosticTimestamp, EventCapacity,
    EventId, EventLog, Proposal, Refusal,
};

#[derive(Debug, Clone, PartialEq, Eq)]
struct TestFact {
    label: String,
    causes: Vec<EventId>,
}

impl TestFact {
    fn root(label: &str) -> Self {
        Self { label: label.to_owned(), causes: Vec::new() }
    }

    fn with_causes(label: &str, causes: Vec<EventId>) -> Self {
        Self { label: label.to_owned(), causes }
    }
}

impl CausalRecord for TestFact {
    fn causes(&self) -> &[EventId] {
        &self.causes
    }
}

fn accept_all<E>() -> impl FnOnce(&EventLog<E>, &E) -> Result<(), &'static str> {
    |_log, _payload| Ok(())
}

#[test]
fn el01_admit_fresh_root_proposal_with_depth_zero() -> Result<(), Box<dyn std::error::Error>> {
    let mut log = EventLog::<TestFact>::default();
    assert!(log.is_empty());
    assert_eq!(log.len(), 0);
    assert_eq!(log.max_events().as_usize(), DEFAULT_MAX_EVENTS);
    assert_eq!(log.max_events(), EventCapacity::MAX);
    assert_eq!(log.causal_depth(EventId::try_new(1, 1)?), None);

    let id = EventId::try_new(1, 1)?;
    let accepted = log.admit(Proposal::new(id, TestFact::root("init")), accept_all())?;

    assert_eq!(accepted.id(), id);
    assert_eq!(accepted.depth(), CausalDepth::ZERO);
    assert_eq!(accepted.payload().label, "init");
    assert_eq!(log.len(), 1);
    assert!(!log.is_empty());
    assert!(log.contains_accepted(id));
    assert!(!log.contains_rejected(id));
    assert_eq!(log.get(id), Some(&accepted));
    assert_eq!(log.causal_depth(id), Some(CausalDepth::ZERO));
    assert_eq!(log.accepted(), std::slice::from_ref(&accepted));
    assert!(log.rejected().is_empty());
    assert_eq!(log.clone(), log);
    assert_ne!(format!("{log:?}"), "");
    assert_ne!(format!("{accepted:?}"), "");
    assert_eq!(accepted.into_payload().label, "init");
    Ok(())
}

#[test]
fn el02_refuse_missing_cause_and_consume_event_id() -> Result<(), Box<dyn std::error::Error>> {
    let mut log = EventLog::<TestFact>::new();
    let id = EventId::try_new(1, 1)?;
    let missing = EventId::try_new(2, 1)?;

    let err =
        log.admit(Proposal::new(id, TestFact::with_causes("bad", vec![missing])), accept_all());
    assert_eq!(err, Err(Refusal::MissingCause(missing)));
    assert!(log.is_empty());
    assert!(log.contains_rejected(id));
    assert!(!log.contains_accepted(id));

    let retry = log.admit(Proposal::new(id, TestFact::root("retry")), accept_all());
    assert_eq!(retry, Err(Refusal::RepeatedRejectedId(id)));
    assert!(log.is_empty());
    assert!(log.contains_rejected(id));
    Ok(())
}

#[test]
fn el03_enforce_same_producer_monotonicity_directly_and_transitively()
-> Result<(), Box<dyn std::error::Error>> {
    let mut log = EventLog::<TestFact>::new();
    let p1_5 = EventId::try_new(1, 5)?;
    let p2_1 = EventId::try_new(2, 1)?;
    let p1_4 = EventId::try_new(1, 4)?;
    let p1_3 = EventId::try_new(1, 3)?;
    let p1_6 = EventId::try_new(1, 6)?;

    log.admit(Proposal::new(p1_5, TestFact::root("a")), accept_all())?;
    log.admit(Proposal::new(p2_1, TestFact::with_causes("b", vec![p1_5])), accept_all())?;

    let direct =
        log.admit(Proposal::new(p1_4, TestFact::with_causes("c", vec![p1_5])), accept_all());
    assert_eq!(direct, Err(Refusal::NonMonotonicProducerCause { proposed: p1_4, cause: p1_5 }));
    assert!(log.contains_rejected(p1_4));

    let transitive =
        log.admit(Proposal::new(p1_3, TestFact::with_causes("d", vec![p2_1])), accept_all());
    assert_eq!(transitive, Err(Refusal::NonMonotonicProducerCause { proposed: p1_3, cause: p1_5 }));
    assert!(log.contains_rejected(p1_3));

    // Strictly greater sequence on producer 1 across transitive ancestor succeeds.
    let ok =
        log.admit(Proposal::new(p1_6, TestFact::with_causes("e", vec![p2_1])), accept_all())?;
    assert_eq!(ok.depth(), CausalDepth::try_new(2)?);
    Ok(())
}

#[test]
fn el04_refuse_repeated_accepted_id_without_marking_rejected()
-> Result<(), Box<dyn std::error::Error>> {
    let mut log = EventLog::<TestFact>::new();
    let id = EventId::try_new(1, 1)?;
    log.admit(Proposal::new(id, TestFact::root("first")), accept_all())?;

    let dup = log.admit(Proposal::new(id, TestFact::root("second")), accept_all());
    assert_eq!(dup, Err(Refusal::RepeatedAcceptedId(id)));
    assert!(log.contains_accepted(id));
    assert!(!log.contains_rejected(id));
    assert_eq!(log.len(), 1);
    Ok(())
}

#[test]
fn el05_refuse_domain_rejection_and_consume_event_id() -> Result<(), Box<dyn std::error::Error>> {
    let mut log = EventLog::<TestFact>::new();
    let id = EventId::try_new(1, 1)?;

    let err = log.admit(Proposal::new(id, TestFact::root("forbidden")), |_log, payload| {
        if payload.label == "forbidden" { Err("policy blocked") } else { Ok(()) }
    });
    assert_eq!(err, Err(Refusal::DomainRejected("policy blocked")));
    assert!(log.is_empty());
    assert!(log.contains_rejected(id));

    let retry = log.admit(Proposal::new(id, TestFact::root("allowed")), accept_all());
    assert_eq!(retry, Err(Refusal::RepeatedRejectedId(id)));
    Ok(())
}

#[test]
fn el06_strip_diagnostic_timestamp_before_minting_accepted()
-> Result<(), Box<dyn std::error::Error>> {
    let id = EventId::try_new(1, 1)?;
    let mut log_a = EventLog::<TestFact>::new();
    let mut log_b = EventLog::<TestFact>::new();

    let acc_a = log_a.admit(
        Proposal::with_diagnostic(id, TestFact::root("same"), DiagnosticTimestamp::new(10)),
        accept_all(),
    )?;
    let acc_b = log_b.admit(
        Proposal::with_diagnostic(id, TestFact::root("same"), DiagnosticTimestamp::new(9_999_999)),
        accept_all(),
    )?;

    assert_eq!(acc_a, acc_b);
    assert_eq!(log_a, log_b);

    let id2 = EventId::try_new(1, 2)?;
    let acc_c = log_b.admit(Proposal::new(id2, TestFact::root("other")), accept_all())?;
    assert_ne!(acc_a, acc_c);
    assert_ne!(log_a, log_b);
    Ok(())
}

#[test]
fn el07_enforce_event_capacity_and_max_causal_depth() -> Result<(), Box<dyn std::error::Error>> {
    let mut capped = EventLog::<TestFact>::with_max_events(EventCapacity::const_new::<1>());
    let e1 = EventId::try_new(1, 1)?;
    let e2 = EventId::try_new(1, 2)?;
    capped.admit(Proposal::new(e1, TestFact::root("one")), accept_all())?;

    let overflow = capped.admit(Proposal::new(e2, TestFact::root("two")), accept_all());
    assert_eq!(overflow, Err(Refusal::CapacityExceeded));
    assert_eq!(capped.len(), 1);
    assert!(capped.contains_rejected(e2));

    // Exercise exact CausalDepth::MAX (65535) at EventCapacity::MAX (65536) and overflow rejection.
    let mut deep = EventLog::<TestFact>::new();
    let mut prev = EventId::try_new(1, 1)?;
    let first = deep.admit(Proposal::new(prev, TestFact::root("")), accept_all())?;
    assert_eq!(first.depth(), CausalDepth::ZERO);

    for seq in 2u64..=65_536 {
        let next = EventId::try_new(1, seq)?;
        let accepted =
            deep.admit(Proposal::new(next, TestFact::with_causes("", vec![prev])), accept_all())?;
        assert_eq!(accepted.depth().as_u32(), u32::try_from(seq - 1)?);
        prev = next;
    }
    assert_eq!(deep.causal_depth(prev), Some(CausalDepth::MAX));

    let too_deep = EventId::try_new(1, 65_537)?;
    let depth_err =
        deep.admit(Proposal::new(too_deep, TestFact::with_causes("", vec![prev])), accept_all());
    assert_eq!(depth_err, Err(Refusal::CapacityExceeded));
    assert!(deep.contains_rejected(too_deep));
    Ok(())
}

#[test]
fn el08_preserve_earlier_depths_and_merge_diamond_clocks() -> Result<(), Box<dyn std::error::Error>>
{
    let mut log = EventLog::<TestFact>::new();
    let p1_1 = EventId::try_new(1, 1)?;
    let p1_3 = EventId::try_new(1, 3)?;
    let p2_1 = EventId::try_new(2, 1)?;
    let p3_1 = EventId::try_new(3, 1)?;
    let p4_1 = EventId::try_new(4, 1)?;
    let p1_2 = EventId::try_new(1, 2)?;

    log.admit(Proposal::new(p1_1, TestFact::root("r1")), accept_all())?;
    log.admit(Proposal::new(p1_3, TestFact::with_causes("a", vec![p1_1])), accept_all())?;
    // Branch 1 sees p1 at seq 3 (depth 2).
    log.admit(Proposal::new(p2_1, TestFact::with_causes("b1", vec![p1_3])), accept_all())?;
    // Branch 2 sees p1 at seq 1 (depth 1).
    log.admit(Proposal::new(p3_1, TestFact::with_causes("b2", vec![p1_1])), accept_all())?;
    // Join sees both branches in order [p3_1 (depth 1, p1=1), p2_1 (depth 2, p1=3)]
    // and then another join in reverse order [p2_1, p3_1] to exercise both clock-merge arms.
    let join_a = log
        .admit(Proposal::new(p4_1, TestFact::with_causes("ja", vec![p3_1, p2_1])), accept_all())?;
    assert_eq!(join_a.depth(), CausalDepth::try_new(3)?);

    let p4_2 = EventId::try_new(4, 2)?;
    let join_b = log
        .admit(Proposal::new(p4_2, TestFact::with_causes("jb", vec![p2_1, p3_1])), accept_all())?;
    assert_eq!(join_b.depth(), CausalDepth::try_new(3)?);

    // Earlier depths never changed.
    assert_eq!(log.causal_depth(p1_1), Some(CausalDepth::ZERO));
    assert_eq!(log.causal_depth(p1_3), Some(CausalDepth::try_new(1)?));
    assert_eq!(log.causal_depth(p2_1), Some(CausalDepth::try_new(2)?));
    assert_eq!(log.causal_depth(p3_1), Some(CausalDepth::try_new(1)?));

    // Producer 1 trying seq 2 after join_a must fail against transitive ancestor p1_3!
    let bad =
        log.admit(Proposal::new(p1_2, TestFact::with_causes("bad", vec![p4_1])), accept_all());
    assert_eq!(bad, Err(Refusal::NonMonotonicProducerCause { proposed: p1_2, cause: p1_3 }));
    Ok(())
}

#[test]
fn el09_validate_causal_linearizations_and_view_independent_depth()
-> Result<(), Box<dyn std::error::Error>> {
    let empty = EventLog::<TestFact>::new();
    assert!(empty.is_valid_causal_order(&[]));

    let mut log = EventLog::<TestFact>::new();
    let root = EventId::try_new(1, 1)?;
    let left = EventId::try_new(2, 1)?;
    let right = EventId::try_new(3, 1)?;
    let join = EventId::try_new(4, 1)?;
    let unknown = EventId::try_new(9, 1)?;

    log.admit(Proposal::new(root, TestFact::root("root")), accept_all())?;
    log.admit(Proposal::new(left, TestFact::with_causes("left", vec![root])), accept_all())?;
    log.admit(Proposal::new(right, TestFact::with_causes("right", vec![root])), accept_all())?;
    log.admit(Proposal::new(join, TestFact::with_causes("join", vec![left, right])), accept_all())?;

    // Both concurrent linearizations are valid.
    assert!(log.is_valid_causal_order(&[root, left, right, join]));
    assert!(log.is_valid_causal_order(&[root, right, left, join]));

    // Wrong length, unknown ID, duplicate ID, and inverted cause order are rejected.
    assert!(!log.is_valid_causal_order(&[root, left, right]));
    assert!(!log.is_valid_causal_order(&[root, left, right, unknown]));
    assert!(!log.is_valid_causal_order(&[root, left, left, join]));
    assert!(!log.is_valid_causal_order(&[left, root, right, join]));
    assert!(!log.is_valid_causal_order(&[root, left, join, right]));

    // Replaying in the alternative valid causal order yields identical causal depths.
    let mut replayed = EventLog::<TestFact>::new();
    for id in [root, right, left, join] {
        let Some(fact) = log.get(id) else {
            return Err("expected accepted event".into());
        };
        replayed.admit(Proposal::new(id, fact.payload().clone()), accept_all())?;
    }
    for id in [root, left, right, join] {
        assert_eq!(replayed.causal_depth(id), log.causal_depth(id));
    }
    Ok(())
}

#[test]
fn el10_restore_accepted_enforces_causal_invariants() -> Result<(), Box<dyn std::error::Error>> {
    let mut log = EventLog::<TestFact>::new();
    let root_id = EventId::try_new(1, 1)?;
    let child_id = EventId::try_new(2, 1)?;
    let bad_id = EventId::try_new(3, 1)?;
    let missing_id = EventId::try_new(9, 1)?;

    let root = log.restore_accepted(root_id, TestFact::root("root"))?;
    let child = log.restore_accepted(child_id, TestFact::with_causes("child", vec![root_id]))?;

    assert_eq!(root.depth(), CausalDepth::ZERO);
    assert_eq!(child.depth(), CausalDepth::try_new(1)?);
    assert_eq!(log.len(), 2);

    let err = log.restore_accepted(bad_id, TestFact::with_causes("corrupt", vec![missing_id]));
    assert_eq!(err, Err(Refusal::MissingCause(missing_id)));
    assert!(log.contains_rejected(bad_id));
    assert!(!log.contains_accepted(bad_id));

    let dup_acc = log.restore_accepted(root_id, TestFact::root("dup"));
    assert_eq!(dup_acc, Err(Refusal::RepeatedAcceptedId(root_id)));
    assert!(log.contains_accepted(root_id));
    assert!(!log.contains_rejected(root_id));

    let dup_rej = log.restore_accepted(bad_id, TestFact::root("dup-rej"));
    assert_eq!(dup_rej, Err(Refusal::RepeatedRejectedId(bad_id)));
    assert!(log.contains_rejected(bad_id));
    Ok(())
}

#[test]
fn el11_record_rejected_preserves_disjointness_and_is_idempotent()
-> Result<(), Box<dyn std::error::Error>> {
    let mut log = EventLog::<TestFact>::new();
    let accepted_id = EventId::try_new(1, 1)?;
    let rejected_id = EventId::try_new(2, 1)?;

    log.admit(Proposal::new(accepted_id, TestFact::root("root")), accept_all())?;

    log.record_rejected(rejected_id)?;
    log.record_rejected(rejected_id)?;
    assert!(log.contains_rejected(rejected_id));
    assert!(!log.contains_accepted(rejected_id));

    let reuse = log.admit(Proposal::new(rejected_id, TestFact::root("late")), accept_all());
    assert_eq!(reuse, Err(Refusal::RepeatedRejectedId(rejected_id)));

    let conflict = log.record_rejected(accepted_id);
    assert_eq!(conflict, Err(Refusal::RepeatedAcceptedId(accepted_id)));
    assert!(!log.contains_rejected(accepted_id));
    Ok(())
}

#[test]
fn el12_snapshot_ids_round_trips_through_recovery() -> Result<(), Box<dyn std::error::Error>> {
    let mut source = EventLog::<TestFact>::new();
    let e1 = EventId::try_new(1, 1)?;
    let e2 = EventId::try_new(2, 1)?;
    let rejected = EventId::try_new(3, 1)?;
    let missing = EventId::try_new(9, 9)?;

    source.admit(Proposal::new(e1, TestFact::root("one")), accept_all())?;
    source.admit(Proposal::new(e2, TestFact::with_causes("two", vec![e1])), accept_all())?;
    drop(
        source.admit(
            Proposal::new(rejected, TestFact::with_causes("bad", vec![missing])),
            accept_all(),
        ),
    );

    let snap = source.snapshot_ids();
    assert_eq!(snap.accepted(), &[e1, e2]);
    assert!(snap.rejected().contains(&rejected));
    assert_eq!(snap.rejected().len(), 1);
    assert_eq!(snap.clone(), snap);
    assert_ne!(format!("{snap:?}"), "");

    let mut recovered = EventLog::<TestFact>::new();
    for item in source.accepted() {
        recovered.restore_accepted(item.id(), item.payload().clone())?;
    }
    for &rej in snap.rejected() {
        recovered.record_rejected(rej)?;
    }

    assert_eq!(recovered.snapshot_ids(), snap);
    assert_eq!(recovered, source);
    Ok(())
}

#[test]
fn admit_with_persist_leaves_log_unchanged_when_persistence_fails()
-> Result<(), Box<dyn std::error::Error>> {
    let mut log = EventLog::<TestFact>::new();
    let e1 = EventId::try_new(1, 1)?;
    let e2 = EventId::try_new(1, 2)?;
    let e3 = EventId::try_new(1, 3)?;
    let missing = EventId::try_new(9, 1)?;

    // Failed persist on acceptance leaves EventLog completely unchanged.
    let before_accept = log.clone();
    let mut seen_accepted = Vec::new();
    let err = log.admit_with_persist(
        Proposal::with_diagnostic(e1, TestFact::root("one"), DiagnosticTimestamp::new(42)),
        accept_all(),
        |decision| match decision {
            Ok(acc) => {
                seen_accepted.push(acc.clone());
                Err("disk full")
            }
            Err(_) => Err("unexpected reject"),
        },
    );
    assert_eq!(err, Err("disk full"));
    assert_eq!(seen_accepted.len(), 1);
    assert_eq!(seen_accepted[0].id(), e1);
    assert_eq!(log, before_accept);

    // Succeeding persist on acceptance commits the exact Accepted fact.
    let mut persisted_accepted = Vec::new();
    let outcome = log.admit_with_persist(
        Proposal::with_diagnostic(e1, TestFact::root("one"), DiagnosticTimestamp::new(99)),
        accept_all(),
        |decision| match decision {
            Ok(acc) => {
                persisted_accepted.push(acc.clone());
                Ok::<(), &str>(())
            }
            Err(_) => Err("unexpected reject hook"),
        },
    )?;
    let accepted = outcome?;
    assert_eq!(persisted_accepted, vec![accepted.clone()]);
    assert_eq!(log.get(e1), Some(&accepted));

    // Failed persist on domain rejection leaves rejected set unchanged.
    let before_domain_reject = log.clone();
    let domain_err = log.admit_with_persist(
        Proposal::new(e2, TestFact::root("blocked")),
        |_log, _payload| Err("policy"),
        |decision| {
            assert_eq!(decision, Err((e2, &Refusal::DomainRejected("policy"))));
            Err("reject write failed")
        },
    );
    assert_eq!(domain_err, Err("reject write failed"));
    assert_eq!(log, before_domain_reject);
    assert!(!log.contains_rejected(e2));

    // Succeeding persist on domain rejection consumes e2.
    let domain_refused = log.admit_with_persist(
        Proposal::new(e2, TestFact::root("blocked")),
        |_log, _payload| Err("policy"),
        |decision| {
            assert_eq!(decision, Err((e2, &Refusal::DomainRejected("policy"))));
            Ok::<(), &str>(())
        },
    )?;
    assert_eq!(domain_refused, Err(Refusal::DomainRejected("policy")));
    assert!(log.contains_rejected(e2));

    // Failed persist on causal refusal leaves rejected set unchanged.
    let before_causal_reject = log.clone();
    let causal_err = log.admit_with_persist(
        Proposal::new(e3, TestFact::with_causes("bad", vec![missing])),
        accept_all(),
        |decision| {
            assert_eq!(decision, Err((e3, &Refusal::MissingCause(missing))));
            Err("causal reject write failed")
        },
    );
    assert_eq!(causal_err, Err("causal reject write failed"));
    assert_eq!(log, before_causal_reject);
    assert!(!log.contains_rejected(e3));

    // RepeatedAcceptedId and RepeatedRejectedId do not mutate the log and must not invoke persist.
    let mut repeat_persist_calls = 0usize;
    let dup_acc = log.admit_with_persist(
        Proposal::new(e1, TestFact::root("dup")),
        accept_all(),
        |_decision| {
            repeat_persist_calls += 1;
            Err::<(), &str>("repeat accepted refusal must not invoke persist")
        },
    )?;
    assert_eq!(dup_acc, Err(Refusal::RepeatedAcceptedId(e1)));
    assert_eq!(repeat_persist_calls, 0);
    assert!(log.contains_accepted(e1));
    assert!(!log.contains_rejected(e1));

    let dup_rej = log.admit_with_persist(
        Proposal::new(e2, TestFact::root("dup-rej")),
        accept_all(),
        |_decision| {
            repeat_persist_calls += 1;
            Err::<(), &str>("repeat rejected refusal must not invoke persist")
        },
    )?;
    assert_eq!(dup_rej, Err(Refusal::RepeatedRejectedId(e2)));
    assert_eq!(repeat_persist_calls, 0);
    assert!(log.contains_rejected(e2));

    Ok(())
}

#[cfg(feature = "serde")]
#[test]
fn snapshot_ids_serde_round_trips() -> Result<(), Box<dyn std::error::Error>> {
    let mut log = EventLog::<TestFact>::new();
    let e1 = EventId::try_new(1, 1)?;
    let e2 = EventId::try_new(2, 1)?;
    log.admit(Proposal::new(e1, TestFact::root("one")), accept_all())?;
    log.record_rejected(e2)?;

    let snap = log.snapshot_ids();
    let json = serde_json::to_string(&snap)?;
    let decoded: symbiote_event_log::EventLogIdSnapshot = serde_json::from_str(&json)?;
    assert_eq!(decoded, snap);

    let duplicate_accepted =
        r#"{"accepted":[{"producer":1,"seq":1},{"producer":1,"seq":1}],"rejected":[]}"#;
    let dup_err =
        serde_json::from_str::<symbiote_event_log::EventLogIdSnapshot>(duplicate_accepted);
    assert!(dup_err.is_err());
    assert!(dup_err.err().is_some_and(|e| e.to_string().contains("duplicate accepted")));

    let duplicate_rejected =
        r#"{"accepted":[],"rejected":[{"producer":2,"seq":1},{"producer":2,"seq":1}]}"#;
    let dup_rej_err =
        serde_json::from_str::<symbiote_event_log::EventLogIdSnapshot>(duplicate_rejected);
    assert!(dup_rej_err.is_err());
    assert!(dup_rej_err.err().is_some_and(|e| e.to_string().contains("duplicate rejected")));

    let overlapping =
        r#"{"accepted":[{"producer":1,"seq":1}],"rejected":[{"producer":1,"seq":1}]}"#;
    let overlap_err = serde_json::from_str::<symbiote_event_log::EventLogIdSnapshot>(overlapping);
    assert!(overlap_err.is_err());
    assert!(
        overlap_err.err().is_some_and(|e| e.to_string().contains("both accepted and rejected"))
    );

    let ordered_distinct = r#"{"accepted":[{"producer":2,"seq":5},{"producer":1,"seq":1}],"rejected":[{"producer":3,"seq":1}]}"#;
    let decoded_ordered: symbiote_event_log::EventLogIdSnapshot =
        serde_json::from_str(ordered_distinct)?;
    assert_eq!(decoded_ordered.accepted(), &[EventId::try_new(2, 5)?, EventId::try_new(1, 1)?]);
    assert!(decoded_ordered.rejected().contains(&EventId::try_new(3, 1)?));
    Ok(())
}

#[cfg(feature = "serde")]
#[test]
fn accepted_serializes_without_diagnostic_metadata() -> Result<(), Box<dyn std::error::Error>> {
    #[derive(Clone, serde::Serialize)]
    struct SerdeFact {
        causes: Vec<EventId>,
    }

    impl CausalRecord for SerdeFact {
        fn causes(&self) -> &[EventId] {
            &self.causes
        }
    }

    let mut log = EventLog::<SerdeFact>::new();
    let id = EventId::try_new(1, 1)?;
    let accepted = log.admit(
        Proposal::with_diagnostic(
            id,
            SerdeFact { causes: Vec::new() },
            DiagnosticTimestamp::new(12345),
        ),
        accept_all(),
    )?;
    let json = serde_json::to_string(&accepted)?;
    assert!(!json.contains("12345"));
    assert!(json.contains("\"depth\":0"));
    Ok(())
}

#[test]
fn wide_fan_in_admission_and_restore_succeed_without_stack_overflow()
-> Result<(), Box<dyn std::error::Error>> {
    const FAN_IN: u64 = 61_500;
    let mut log = EventLog::<TestFact>::new();
    let mut causes = Vec::with_capacity(usize::try_from(FAN_IN)?);

    let root_id = EventId::try_new(1, 1)?;
    log.admit(Proposal::new(root_id, TestFact::root("root")), accept_all())?;
    causes.push(root_id);

    for seq in 2..=FAN_IN {
        let id = EventId::try_new(1, seq)?;
        log.admit(Proposal::new(id, TestFact::with_causes("branch", vec![root_id])), accept_all())?;
        causes.push(id);
    }

    let join_id = EventId::try_new(2, 1)?;
    let joined = log.admit(
        Proposal::new(join_id, TestFact::with_causes("join", causes.clone())),
        accept_all(),
    )?;
    assert_eq!(joined.depth(), CausalDepth::const_new::<2>());

    let mut restored_log = EventLog::<TestFact>::new();
    restored_log.restore_accepted(root_id, TestFact::root("root"))?;
    for seq in 2..=FAN_IN {
        let id = EventId::try_new(1, seq)?;
        restored_log.restore_accepted(id, TestFact::with_causes("branch", vec![root_id]))?;
    }
    let restored_join =
        restored_log.restore_accepted(join_id, TestFact::with_causes("join", causes))?;
    assert_eq!(restored_join.depth(), CausalDepth::const_new::<2>());
    Ok(())
}

#[test]
fn el13_bound_rejected_id_set_growth_at_capacity() -> Result<(), Box<dyn std::error::Error>> {
    let mut log = EventLog::<TestFact>::with_max_events(EventCapacity::const_new::<2>());
    assert_eq!(log.max_events(), EventCapacity::const_new::<2>());
    assert_eq!(log.max_rejected(), EventCapacity::const_new::<2>());

    for seq in 1..=2 {
        drop(
            log.admit(
                Proposal::new(EventId::try_new(1, seq)?, TestFact::root("ok")),
                accept_all(),
            )?,
        );
    }

    let r1 = EventId::try_new(2, 1)?;
    let r2 = EventId::try_new(2, 2)?;
    let r3 = EventId::try_new(2, 3)?;
    let r4 = EventId::try_new(2, 4)?;

    let mut persist_calls = 0usize;
    for id in [r1, r2, r3, r4] {
        let outcome = log.admit_with_persist(
            Proposal::new(id, TestFact::root("overflow")),
            accept_all(),
            |decision| {
                if decision.is_err() {
                    persist_calls += 1;
                }
                Ok::<(), &str>(())
            },
        );
        assert_eq!(outcome, Ok(Err(Refusal::CapacityExceeded)));
    }

    assert_eq!(persist_calls, 2);
    assert_eq!(log.rejected().len(), 2);
    assert!(log.contains_rejected(r1));
    assert!(log.contains_rejected(r2));
    assert!(!log.contains_rejected(r3));
    assert!(!log.contains_rejected(r4));
    assert_eq!(log.snapshot_ids().rejected().len(), 2);

    // Repeating an already-recorded rejected ID stays RepeatedRejectedId, while
    // record_rejected remains idempotent for existing entries and rejects fresh IDs.
    assert_eq!(
        log.admit(Proposal::new(r1, TestFact::root("dup")), accept_all()),
        Err(Refusal::RepeatedRejectedId(r1))
    );
    assert_eq!(log.record_rejected(r1), Ok(()));
    assert_eq!(log.record_rejected(r3), Err(Refusal::CapacityExceeded));
    assert_eq!(log.rejected().len(), 2);

    // Asymmetric limits also cap domain and causal rejections before accepted capacity fills.
    let mut asym = EventLog::<TestFact>::with_limits(
        EventCapacity::const_new::<8>(),
        EventCapacity::const_new::<1>(),
    );
    assert_eq!(asym.max_events(), EventCapacity::const_new::<8>());
    assert_eq!(asym.max_rejected(), EventCapacity::const_new::<1>());
    assert_eq!(
        asym.admit(Proposal::new(r1, TestFact::root("bad")), |_, _| Err("domain")),
        Err(Refusal::DomainRejected("domain"))
    );
    assert_eq!(
        asym.admit(Proposal::new(r2, TestFact::root("bad2")), |_, _| Err("domain")),
        Err(Refusal::CapacityExceeded)
    );
    assert_eq!(
        asym.restore_accepted(r3, TestFact::with_causes("missing", vec![r4])),
        Err(Refusal::CapacityExceeded)
    );
    assert_eq!(asym.rejected().len(), 1);
    assert!(asym.contains_rejected(r1));
    assert!(!asym.contains_rejected(r2));
    assert!(!asym.contains_rejected(r3));
    Ok(())
}

#[test]
fn exhausted_rejected_capacity_with_remaining_acceptance_does_not_consume_overflow_id()
-> Result<(), Box<dyn std::error::Error>> {
    // Arrange: accepted capacity still has room (4), while rejected capacity is 1.
    let mut log = EventLog::<TestFact>::with_limits(
        EventCapacity::const_new::<4>(),
        EventCapacity::const_new::<1>(),
    );
    let recorded_rejected = EventId::try_new(1, 1)?;
    let domain_overflow = EventId::try_new(1, 2)?;
    let causal_overflow = EventId::try_new(1, 3)?;
    let missing_cause = EventId::try_new(9, 1)?;

    // Fill rejected capacity with one recorded domain refusal (persisted once).
    let mut persist_refusals = 0usize;
    let first = log.admit_with_persist(
        Proposal::new(recorded_rejected, TestFact::root("bad-1")),
        |_, _| Err("domain-denied"),
        |decision| {
            assert!(decision.is_err());
            persist_refusals += 1;
            Ok::<(), &str>(())
        },
    )?;
    assert_eq!(first, Err(Refusal::DomainRejected("domain-denied")));
    assert_eq!(persist_refusals, 1);
    assert!(log.contains_rejected(recorded_rejected));

    // Act & Assert: once rejected capacity is exhausted, fresh domain and causal
    // refusals return CapacityExceeded without recording or persisting their IDs.
    let mut overflow_persist_calls = 0usize;
    let domain_res = log.admit_with_persist(
        Proposal::new(domain_overflow, TestFact::root("bad-2")),
        |_, _| Err("domain-denied"),
        |_| {
            overflow_persist_calls += 1;
            Ok::<(), &str>(())
        },
    )?;
    assert_eq!(domain_res, Err(Refusal::CapacityExceeded));

    let causal_res = log.admit_with_persist(
        Proposal::new(causal_overflow, TestFact::with_causes("bad-3", vec![missing_cause])),
        accept_all(),
        |_| {
            overflow_persist_calls += 1;
            Ok::<(), &str>(())
        },
    )?;
    assert_eq!(causal_res, Err(Refusal::CapacityExceeded));
    assert_eq!(overflow_persist_calls, 0);
    assert!(!log.contains_rejected(domain_overflow));
    assert!(!log.contains_rejected(causal_overflow));

    // Because overflow IDs were not recorded and acceptance capacity remains,
    // valid proposals carrying those overflow IDs can still be admitted and persisted.
    let mut accepted_persist_calls = 0usize;
    let admitted_domain = log.admit_with_persist(
        Proposal::new(domain_overflow, TestFact::root("valid-after-domain-overflow")),
        accept_all(),
        |decision| {
            assert!(decision.is_ok());
            accepted_persist_calls += 1;
            Ok::<(), &str>(())
        },
    )??;
    assert_eq!(admitted_domain.id(), domain_overflow);

    let admitted_causal = log.admit_with_persist(
        Proposal::new(causal_overflow, TestFact::root("valid-after-causal-overflow")),
        accept_all(),
        |decision| {
            assert!(decision.is_ok());
            accepted_persist_calls += 1;
            Ok::<(), &str>(())
        },
    )??;
    assert_eq!(admitted_causal.id(), causal_overflow);
    assert_eq!(accepted_persist_calls, 2);
    assert!(log.contains_accepted(domain_overflow));
    assert!(log.contains_accepted(causal_overflow));

    // Contrast: the ID recorded before exhaustion remains permanently consumed.
    let mut repeat_persist_calls = 0usize;
    let repeat_recorded = log.admit_with_persist(
        Proposal::new(recorded_rejected, TestFact::root("valid-but-recorded-rejected")),
        accept_all(),
        |_| {
            repeat_persist_calls += 1;
            Ok::<(), &str>(())
        },
    )?;
    assert_eq!(repeat_recorded, Err(Refusal::RepeatedRejectedId(recorded_rejected)));
    assert_eq!(repeat_persist_calls, 0);
    assert!(!log.contains_accepted(recorded_rejected));
    Ok(())
}

mod proptests {
    use super::*;

    proptest! {
            #[test]
            fn prop_rejected_set_never_exceeds_max_rejected(
            max_events in 1usize..=6,
            max_rejected in 1usize..=6,
            ops in prop::collection::vec((1u16..=4, 1u64..=16, any::<bool>()), 1..40),
        ) {
            let Some(max_events_cap) = EventCapacity::try_from_usize(max_events) else {
                return Ok(());
            };
            let Some(max_rejected_cap) = EventCapacity::try_from_usize(max_rejected) else {
                return Ok(());
            };
            let mut log = EventLog::<TestFact>::with_limits(max_events_cap, max_rejected_cap);
            for (producer, seq, allow_domain) in ops {
                let Ok(id) = EventId::try_new(producer, seq) else {
                    continue;
                };
                drop(log.admit(Proposal::new(id, TestFact::root("p")), |_, _| {
                    if allow_domain { Ok(()) } else { Err("nope") }
                }));
                prop_assert!(log.len() <= max_events);
                prop_assert!(log.rejected().len() <= max_rejected);
            }
        }

        #[test]
        fn prop_admit_preserves_disjointness_and_depth_stability(
            ops in prop::collection::vec((1u16..=4, 1u64..=8, prop::collection::vec(0usize..8, 0..=3), any::<bool>()), 1..30)
        ) {
            let mut log = EventLog::<TestFact>::new();

            for (producer, seq, cause_picks, allow_domain) in ops {
                let Ok(id) = EventId::try_new(producer, seq) else {
                    continue;
                };
                let accepted_snapshot: Vec<(EventId, CausalDepth)> =
                    log.accepted().iter().map(|a| (a.id(), a.depth())).collect();
                let rejected_before = log.rejected().clone();

                let mut causes = Vec::new();
                for pick in cause_picks {
                    if !accepted_snapshot.is_empty() {
                        causes.push(accepted_snapshot[pick % accepted_snapshot.len()].0);
                    }
                }

                let res = log.admit(Proposal::new(id, TestFact::with_causes("p", causes)), |_, _| {
                    if allow_domain { Ok(()) } else { Err("nope") }
                });

                // Disjointness always holds.
                for item in log.accepted() {
                    prop_assert!(!log.contains_rejected(item.id()));
                }
                // Previously rejected IDs stay rejected forever.
                for &rej in &rejected_before {
                    prop_assert!(log.contains_rejected(rej));
                    prop_assert!(!log.contains_accepted(rej));
                }
                // Earlier causal depths are strictly stable.
                for &(prev_id, prev_depth) in &accepted_snapshot {
                    prop_assert_eq!(log.causal_depth(prev_id), Some(prev_depth));
                }
                // On refusal of a fresh ID, ID is permanently consumed.
                if let Err(err) = res
                    && !matches!(err, Refusal::RepeatedAcceptedId(_))
                {
                    prop_assert!(log.contains_rejected(id));
                }
            }
        }

        #[test]
        fn prop_causal_depth_is_invariant_across_valid_linearizations(
            ops in prop::collection::vec((1u16..=4, 1u64..=10, prop::collection::vec(0usize..10, 0..=3)), 1..20)
        ) {
            let mut log = EventLog::<TestFact>::new();
            for (producer, seq, cause_picks) in ops {
                let Ok(id) = EventId::try_new(producer, seq) else {
                    continue;
                };
                let existing: Vec<EventId> = log.accepted().iter().map(Accepted::id).collect();
                let mut causes = Vec::new();
                for pick in cause_picks {
                    if !existing.is_empty() {
                        causes.push(existing[pick % existing.len()]);
                    }
                }
                drop(log.admit(Proposal::new(id, TestFact::with_causes("p", causes)), accept_all()));
            }

            let original_ids: Vec<EventId> = log.accepted().iter().map(Accepted::id).collect();
            prop_assert!(log.is_valid_causal_order(&original_ids));

            // Build a reverse-preference valid causal linearization via Kahn's algorithm.
            let mut remaining: Vec<EventId> = original_ids.clone();
            remaining.reverse();
            let mut alt_order = Vec::with_capacity(original_ids.len());
            while !remaining.is_empty() {
                let next_pos = remaining.iter().position(|&cand| {
                    log.get(cand).is_some_and(|acc| {
                        acc.payload().causes().iter().all(|c| alt_order.contains(c))
                    })
                });
                prop_assert!(next_pos.is_some());
                if let Some(pos) = next_pos {
                    alt_order.push(remaining.remove(pos));
                }
            }

            prop_assert!(log.is_valid_causal_order(&alt_order));

            let mut replayed = EventLog::<TestFact>::new();
            for &id in &alt_order {
                if let Some(acc) = log.get(id) {
                    let admitted =
                        replayed.admit(Proposal::new(id, acc.payload().clone()), accept_all());
                    prop_assert!(admitted.is_ok());
                }
            }

            for &id in &original_ids {
                prop_assert_eq!(replayed.causal_depth(id), log.causal_depth(id));
            }
        }
    }
}
